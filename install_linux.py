#!/usr/bin/env python3
"""Transactional per-user installer for the Linux systemd backend.

This installer deliberately has no privileged mode.  It installs immutable,
content-addressed Python runtimes beneath the current user's XDG data tree and
only writes systemd *user* units.  The manager owns continuous reconciliation;
the internal ``--manager-child-only`` mode creates one exact-ID one-shot job.
"""

from __future__ import annotations

import argparse
import contextlib
import dataclasses
import datetime as dt
import hashlib
import importlib.util
import json
import os
import platform
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from types import ModuleType
from typing import Any, Iterator, Mapping, Sequence


APP_VERSION = "3.0.0-beta.14"
MINIMUM_CODEX_VERSION = (0, 144, 1)
MANIFEST_MAX_BYTES = 256 * 1024
MANAGER_SERVICE = "codex-reset-manager-sync.service"
MANAGER_TIMER = "codex-reset-manager-sync.timer"
MANAGER_ENVIRONMENT_KEYS = {"CODEX_HOME", "CODEX_RESET_NPM", "PATH"}
SYSTEM_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
LIVE_SYSTEM_PATH = "/usr/bin:/bin"
CONSUME_UNIT_RE = re.compile(
    r"codex-reset-consume-(?P<credit>[0-9a-f]{12})-(?P<job>[0-9a-f]{8})\.timer"
)
TERMINAL_STATES = {
    "SUCCEEDED",
    "NO_ACTION",
    "FAILED",
    "INDETERMINATE",
    "DISARMED",
    "CLEANED",
    "SUPERSEDED_CLI",
}
UTC = dt.timezone.utc


class InstallError(RuntimeError):
    """A fail-closed installer error safe to show to the user."""


class _ReservationChanged(InstallError):
    """Positive evidence of a change, as opposed to an unanswered query."""


@dataclasses.dataclass(frozen=True)
class Layout:
    root: Path
    runners: Path
    installers: Path
    manifests: Path
    state: Path
    logs: Path
    unit_dir: Path
    wrapper: Path


@dataclasses.dataclass(frozen=True)
class RuntimeFiles:
    python: Path
    codex: Path
    codex_home: Path
    guard: Path
    manager: Path | None
    installer: Path
    npm: Path | None = None


@dataclasses.dataclass(frozen=True)
class FileSnapshot:
    exists: bool
    data: bytes = b""
    mode: int = 0


@dataclasses.dataclass(frozen=True)
class UnitState:
    enabled: bool
    active: bool


def _run(
    command: Sequence[str | os.PathLike[str]],
    *,
    timeout: float = 60,
    env: Mapping[str, str] | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    try:
        completed = subprocess.run(
            [os.fspath(item) for item in command],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
            env=dict(env) if env is not None else None,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise InstallError(f"command failed to run: {command[0]}") from error
    if check and completed.returncode != 0:
        detail = completed.stderr.strip().splitlines()
        suffix = f": {detail[-1]}" if detail else ""
        raise InstallError(f"command failed: {command[0]}{suffix}")
    return completed


def _require_linux_user_session() -> None:
    if sys.platform != "linux" or os.name != "posix":
        raise InstallError("The Linux installer requires native Linux.")
    if os.geteuid() == 0:
        raise InstallError("Do not run this installer with sudo or as root.")
    with contextlib.suppress(OSError):
        kernel_release = Path("/proc/sys/kernel/osrelease").read_text(encoding="ascii").casefold()
        if "microsoft" in kernel_release:
            raise InstallError("WSL is not supported by the Linux installer.")
    if os.environ.get("WSL_INTEROP") or os.environ.get("WSL_DISTRO_NAME"):
        raise InstallError("WSL is not supported by the Linux installer.")
    if not Path("/run/systemd/system").is_dir():
        raise InstallError("A systemd-based Linux installation is required.")
    if not os.environ.get("XDG_RUNTIME_DIR"):
        raise InstallError("A logged-in systemd user session is required.")
    _run(["systemctl", "--user", "show-environment"], timeout=20)
    linger = _run(
        ["loginctl", "show-user", str(os.geteuid()), "-p", "Linger", "--value"],
        timeout=20,
    )
    if linger.stdout.strip() != "no":
        raise InstallError(
            "User lingering must be disabled; this tool runs only while the user is logged in."
        )


def _resolve_layout(install_root: Path | None = None) -> Layout:
    home = Path.home().resolve()
    data_home = Path(os.environ.get("XDG_DATA_HOME") or home / ".local" / "share")
    root = (install_root or data_home / "codex-usage-limit-auto-reset").expanduser().resolve()
    return Layout(
        root=root,
        runners=root / "runners",
        installers=root / "installers",
        manifests=root / "manifests",
        state=root / "state",
        logs=root / "logs",
        # Keep the scheduler path stable even if a shell changes
        # XDG_CONFIG_HOME between installation and a later manager run.
        unit_dir=home / ".config" / "systemd" / "user",
        wrapper=home / ".local" / "bin" / "codex-reset-manager",
    )


def _ensure_private_directory(path: Path) -> None:
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    if path.is_symlink() or not path.is_dir():
        raise InstallError(f"Expected a private directory: {path}")
    metadata = path.stat()
    if metadata.st_uid != os.geteuid():
        raise InstallError(f"Directory is not owned by the current user: {path}")
    os.chmod(path, 0o700)
    if stat.S_IMODE(path.stat().st_mode) != 0o700:
        raise InstallError(f"Could not secure directory permissions: {path}")


def _ensure_shared_directory(path: Path) -> None:
    """Create a conventional user directory without tightening shared parents."""
    path.mkdir(mode=0o755, parents=True, exist_ok=True)
    if path.is_symlink() or not path.is_dir():
        raise InstallError(f"Expected a user directory: {path}")
    metadata = path.stat()
    if metadata.st_uid != os.geteuid():
        raise InstallError(f"Directory is not owned by the current user: {path}")


def _ensure_unit_directory(path: Path) -> None:
    """Create but never repair the exact systemd user-unit security boundary."""
    path.mkdir(mode=0o755, parents=True, exist_ok=True)
    if path.is_symlink() or not path.is_dir():
        raise InstallError("The systemd user-unit path must be a non-symbolic-link directory.")
    metadata = path.stat()
    if metadata.st_uid != os.geteuid() or metadata.st_mode & 0o022:
        raise InstallError(
            "The systemd user-unit directory must be user-owned and not group- or world-writable."
        )


def _prepare_directories(layout: Layout) -> None:
    for directory in (
        layout.root,
        layout.runners,
        layout.installers,
        layout.manifests,
        layout.state,
        layout.logs,
    ):
        _ensure_private_directory(directory)
    _ensure_unit_directory(layout.unit_dir)
    _ensure_shared_directory(layout.wrapper.parent)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _canonical_file(path: Path, description: str, *, suffix: str | None = None) -> Path:
    resolved = path.expanduser().resolve(strict=True)
    if not resolved.is_file():
        raise InstallError(f"{description} is not a regular file: {resolved}")
    if suffix is not None and resolved.suffix != suffix:
        raise InstallError(f"{description} must end with {suffix}.")
    return resolved


def _atomic_write(path: Path, data: bytes, mode: int) -> None:
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.{uuid.uuid4().hex}.tmp")
    try:
        descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
        with os.fdopen(descriptor, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    finally:
        with contextlib.suppress(FileNotFoundError):
            temporary.unlink()


def _snapshot(path: Path) -> FileSnapshot:
    if path.is_symlink():
        raise InstallError(f"Refusing to replace a non-regular path: {path}")
    if not path.exists():
        return FileSnapshot(False)
    if not path.is_file():
        raise InstallError(f"Refusing to replace a non-regular path: {path}")
    metadata = path.stat()
    current_uid = getattr(os, "geteuid", lambda: metadata.st_uid)()
    if metadata.st_uid != current_uid:
        raise InstallError(f"File is not owned by the current user: {path}")
    return FileSnapshot(True, path.read_bytes(), stat.S_IMODE(metadata.st_mode))


def _restore(path: Path, snapshot: FileSnapshot) -> None:
    if snapshot.exists:
        _atomic_write(path, snapshot.data, snapshot.mode)
    else:
        with contextlib.suppress(FileNotFoundError):
            path.unlink()


def _install_immutable(source: Path, directory: Path, stem: str) -> Path:
    digest = _sha256(source)
    destination = directory / f"{stem}-{digest}.py"
    if destination.exists():
        if destination.is_symlink() or not destination.is_file() or _sha256(destination) != digest:
            raise InstallError(f"Immutable runtime path has unexpected content: {destination}")
    else:
        _atomic_write(destination, source.read_bytes(), 0o500)
    if _sha256(destination) != digest:
        raise InstallError(f"Installed runtime hash differs from source: {destination}")
    os.chmod(destination, 0o500)
    return destination.resolve()


def _python_probe(path: Path) -> Mapping[str, Any]:
    script = (
        "import json,platform,sys,sysconfig;"
        "print(json.dumps({"
        "'implementation':platform.python_implementation(),"
        "'version':list(sys.version_info[:3]),"
        "'releaselevel':sys.version_info.releaselevel,"
        "'prefix':sys.prefix,'basePrefix':sys.base_prefix,"
        "'gilDisabled':bool(sysconfig.get_config_var('Py_GIL_DISABLED') or 0),"
        "'gilEnabled':bool(getattr(sys,'_is_gil_enabled',lambda:True)())"
        "},sort_keys=True))"
    )
    completed = _run([path, "-I", "-c", script], timeout=20)
    try:
        value = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise InstallError("Python capability probe did not return valid JSON.") from error
    if not isinstance(value, Mapping):
        raise InstallError("Python capability probe returned an invalid document.")
    return value


def _validate_python(requested: Path | None) -> Path:
    selected = requested or Path(sys.executable)
    try:
        candidate = _canonical_file(selected, "Python runtime")
    except InstallError:
        raise
    except (OSError, RuntimeError) as error:
        raise InstallError(f"Python was not found: {selected}") from error
    probe = _python_probe(candidate)
    version = probe.get("version")
    if (
        probe.get("implementation") != "CPython"
        or not isinstance(version, list)
        or len(version) != 3
        or any(type(item) is not int for item in version)
        or tuple(version[:2]) < (3, 11)
        or probe.get("releaselevel") != "final"
        or probe.get("prefix") != probe.get("basePrefix")
        or probe.get("gilDisabled") is not False
        or probe.get("gilEnabled") is not True
    ):
        raise InstallError(
            "A final, GIL-enabled base CPython 3.11+ installation is required."
        )
    return candidate


def _pinned_python_problem(python: Path) -> str | None:
    """Say why a pinned interpreter is unusable, or None while it still works."""
    unchecked = f"The pinned Python could not be checked: {python}"
    try:
        resolved = python.resolve(strict=True)
    except (FileNotFoundError, NotADirectoryError):
        return "is missing"
    except (OSError, RuntimeError) as error:
        raise InstallError(unchecked) from error
    if resolved != python:
        return "now points to another file"
    try:
        _validate_python(python)
    except InstallError as error:
        # A slow host is not proof that the interpreter changed.
        if isinstance(error.__cause__, subprocess.TimeoutExpired):
            raise InstallError(unchecked) from error
        return "no longer works as a supported Python"
    return None


def _parse_manager_environment(data: bytes) -> dict[str, str]:
    try:
        text = data.decode("utf-8")
    except UnicodeError as error:
        raise InstallError("Existing ManagerSync service is not valid UTF-8.") from error
    environment: dict[str, str] = {}
    for line in text.splitlines():
        if not line.startswith("Environment="):
            continue
        try:
            words = shlex.split(line.removeprefix("Environment="), posix=True)
        except ValueError as error:
            raise InstallError("Existing ManagerSync environment pin is malformed.") from error
        if not words:
            raise InstallError("Existing ManagerSync environment pin is malformed.")
        for word in words:
            if "=" not in word:
                raise InstallError("Existing ManagerSync environment pin is malformed.")
            name, value = word.split("=", 1)
            if re.fullmatch(r"[A-Z_][A-Z0-9_]*", name) is None or name in environment:
                raise InstallError("Existing ManagerSync environment pin is ambiguous.")
            if "%" in value.replace("%%", ""):
                raise InstallError("Existing ManagerSync environment contains a systemd specifier.")
            environment[name] = value.replace("%%", "%")
    if environment.keys() - {"NPM_CONFIG_PREFIX"} != MANAGER_ENVIRONMENT_KEYS:
        raise InstallError(
            "Existing ManagerSync environment must contain exactly CODEX_HOME, "
            "CODEX_RESET_NPM, and PATH, with an optional NPM_CONFIG_PREFIX."
        )
    if "NPM_CONFIG_PREFIX" in environment:
        prefix = Path(environment["NPM_CONFIG_PREFIX"])
        if not prefix.is_absolute() or ".." in prefix.parts:
            raise InstallError("Existing ManagerSync npm prefix must be an absolute path.")
    return environment


def _existing_manager_environment(layout: Layout) -> dict[str, str]:
    service_path = layout.unit_dir / MANAGER_SERVICE
    if not service_path.exists():
        return {}
    if service_path.is_symlink() or not service_path.is_file():
        raise InstallError("Existing ManagerSync service is not a regular file.")
    return _parse_manager_environment(service_path.read_bytes())


def _existing_codex_home_pin(layout: Layout) -> Path | None:
    value = _existing_manager_environment(layout).get("CODEX_HOME")
    if value is None:
        return None
    path = Path(value).expanduser()
    if not path.is_absolute():
        raise InstallError("Existing ManagerSync CODEX_HOME pin is not absolute.")
    return path.resolve()


def _safe_linux_owner(metadata: os.stat_result, description: str) -> None:
    getuid = getattr(os, "getuid", None)
    current_uid = getuid() if callable(getuid) else metadata.st_uid
    if metadata.st_uid not in {0, current_uid}:
        raise InstallError(f"{description} has an unexpected owner.")


def _validate_safe_linux_path(
    path: Path, *, description: str, directory: bool, executable: bool = False
) -> None:
    if path.is_symlink():
        raise InstallError(f"{description} must not be a symbolic link.")
    try:
        metadata = path.stat()
    except OSError as error:
        raise InstallError(f"{description} could not be inspected.") from error
    if directory:
        if not stat.S_ISDIR(metadata.st_mode):
            raise InstallError(f"{description} is not a directory.")
    elif not stat.S_ISREG(metadata.st_mode):
        raise InstallError(f"{description} is not a regular file.")
    _safe_linux_owner(metadata, description)
    if metadata.st_mode & 0o022:
        raise InstallError(f"{description} is group- or world-writable.")
    if executable and metadata.st_mode & 0o111 == 0:
        raise InstallError(f"{description} is not executable.")


def _missing_npm_path(description: str) -> InstallError:
    return InstallError(
        f"{description} was not found.\n"
        "Check 'command -v npm' and 'command -v node'. Use npm and node in the same directory "
        "with Codex installed globally.\n"
        "To change npm, use your absolute path, e.g. 'sh setup-linux.sh --npm-path /opt/node/bin/npm'."
    )


def _validate_npm_launcher_link(path: Path, description: str) -> None:
    try:
        metadata = path.lstat()
    except (FileNotFoundError, NotADirectoryError) as error:
        raise _missing_npm_path(description) from error
    except OSError as error:
        raise InstallError(f"{description} could not be inspected.") from error
    _safe_linux_owner(metadata, description)
    if path.is_symlink():
        try:
            target = path.resolve(strict=True)
        except (FileNotFoundError, NotADirectoryError) as error:
            raise _missing_npm_path(f"{description} symbolic-link target") from error
        except OSError as error:
            raise InstallError(f"{description} symbolic-link target is invalid.") from error
        _validate_safe_linux_path(
            target,
            description=f"{description} symbolic-link target",
            directory=False,
            executable=True,
        )
        return
    _validate_safe_linux_path(
        path, description=description, directory=False, executable=True
    )


def _validate_npm_launcher(path: Path) -> Path:
    candidate = path.expanduser()
    if not candidate.is_absolute() or candidate.name != "npm":
        raise InstallError("npm launcher must be an absolute path named npm.")
    if any(character in os.fspath(candidate) for character in "\x00\r\n"):
        raise InstallError("npm launcher path contains a control character.")
    try:
        launcher_directory = candidate.parent.resolve(strict=True)
    except (FileNotFoundError, NotADirectoryError) as error:
        raise _missing_npm_path("npm launcher directory") from error
    except OSError as error:
        raise InstallError("npm launcher directory could not be resolved.") from error
    _validate_safe_linux_path(
        launcher_directory,
        description="npm launcher directory",
        directory=True,
    )
    launcher = launcher_directory / "npm"
    _validate_npm_launcher_link(launcher, "npm launcher")
    _validate_npm_launcher_link(launcher_directory / "node", "npm node runtime")
    return launcher


def _deterministic_path(npm: Path) -> str:
    return f"{npm.parent}:{SYSTEM_PATH}"


def _pinned_npm_environment(npm: Path) -> dict[str, str]:
    environment = os.environ.copy()
    environment["CODEX_RESET_NPM"] = str(npm)
    environment["PATH"] = _deterministic_path(npm)
    return environment


@contextlib.contextmanager
def _pinned_npm_process_environment(npm: Path, pins: Mapping[str, str] | None = None) -> Iterator[None]:
    environment = {"CODEX_RESET_NPM": str(npm), "PATH": _deterministic_path(npm), **(pins or {})}
    # A pinned lookup must not depend on interactive npm configuration,
    # including the lowercase prefix npm may pass to scripts.
    config = {key for key in os.environ if key.upper().startswith("NPM_CONFIG_")} if pins else set()
    previous = {key: os.environ[key] for key in config | environment.keys() if key in os.environ}
    try:
        for key in config:
            del os.environ[key]
        os.environ.update(environment)
        yield
    finally:
        for key in environment:
            os.environ.pop(key, None)
        os.environ.update(previous)


def _existing_npm_pin(layout: Layout, *, verify_loaded: bool) -> tuple[Path, str | None] | None:
    service_path = layout.unit_dir / MANAGER_SERVICE
    if not service_path.exists():
        return None
    if service_path.is_symlink() or not service_path.is_file():
        raise InstallError("Existing ManagerSync service is not a regular file.")
    service_bytes = service_path.read_bytes()
    environment = _parse_manager_environment(service_bytes)
    npm_value = environment.get("CODEX_RESET_NPM")
    path_value = environment.get("PATH")
    if npm_value is None and path_value is None:
        return None
    if npm_value is None or path_value is None:
        raise InstallError("Existing ManagerSync npm pin is incomplete.")
    npm = _validate_npm_launcher(Path(npm_value))
    if path_value != _deterministic_path(npm):
        raise InstallError("Existing ManagerSync PATH does not match its npm pin.")
    if verify_loaded:
        _validate_loaded_unit(MANAGER_SERVICE, service_path, service_bytes)
    return npm, environment.get("NPM_CONFIG_PREFIX")


def _select_npm(layout: Layout, requested: Path | None) -> Path:
    if requested is not None:
        return _validate_npm_launcher(requested)
    existing = _existing_npm_pin(layout, verify_loaded=True)
    if existing is not None:
        return existing[0]
    discovered = shutil.which("npm")
    if not discovered:
        raise _missing_npm_path("npm on the interactive PATH")
    return _validate_npm_launcher(Path(discovered))


def _require_child_npm_context(layout: Layout) -> Path:
    pin = _existing_npm_pin(layout, verify_loaded=True)
    if pin is None:
        raise InstallError("ManagerSync has no verified npm environment pin.")
    pinned, prefix = pin
    if (os.environ.get("CODEX_RESET_NPM") != str(pinned)
            or os.environ.get("PATH") != _deterministic_path(pinned)):
        raise InstallError("Child npm environment differs from the loaded ManagerSync pin.")
    if prefix is not None and (os.environ.get("NPM_CONFIG_PREFIX") != prefix or any(
            value != prefix for key, value in os.environ.items() if key.upper() == "NPM_CONFIG_PREFIX")):
        raise InstallError("Child npm prefix differs from the loaded ManagerSync pin.")
    return pinned


def _validate_codex_home(path: Path) -> Path:
    if any(character in os.fspath(path) for character in "\x00\r\n"):
        raise InstallError("CODEX_HOME contains a control character.")
    unresolved = path.expanduser()
    if not unresolved.is_absolute() or unresolved.is_symlink():
        raise InstallError("CODEX_HOME must be an absolute, non-symbolic-link directory.")
    resolved = unresolved.resolve(strict=True)
    if not resolved.is_dir():
        raise InstallError("CODEX_HOME is not a directory.")
    metadata = resolved.stat()
    if metadata.st_uid != os.geteuid() or metadata.st_mode & 0o022:
        raise InstallError("CODEX_HOME must be user-owned and not group- or world-writable.")
    return resolved


def _select_codex_home(layout: Layout, requested: Path | None) -> Path:
    if requested is not None:
        return _validate_codex_home(requested)
    existing = _existing_codex_home_pin(layout)
    if existing is not None:
        return _validate_codex_home(existing)
    configured = Path(os.environ.get("CODEX_HOME", Path.home() / ".codex"))
    return _validate_codex_home(configured)


def _json_bytes(value: Mapping[str, Any]) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def _manifest_bytes(path: Path) -> bytes:
    with path.open("rb") as stream:
        data = stream.read(MANIFEST_MAX_BYTES + 1)
    if len(data) > MANIFEST_MAX_BYTES:
        raise _ReservationChanged(f"Manifest exceeds the size limit: {path}")
    return data


def _read_json(path: Path, description: str, *, manifest: bool = False) -> dict[str, Any]:
    try:
        text = _manifest_bytes(path).decode("utf-8") if manifest else path.read_text(encoding="utf-8")
        value = json.loads(text)
    except (OSError, ValueError, RecursionError) as error:
        raise InstallError(f"{description} is not valid JSON: {path}") from error
    if not isinstance(value, dict):
        raise InstallError(f"{description} must be a JSON object: {path}")
    return value


def _version_tuple(text: str) -> tuple[int, int, int]:
    match = re.fullmatch(r"(?:codex-cli )?(\d+)\.(\d+)\.(\d+)", text.strip())
    if match is None:
        raise InstallError("Codex CLI returned an unsupported version string.")
    return tuple(int(part) for part in match.groups())


def _npm_root(npm: Path) -> Path:
    completed = _run(
        [npm, "root", "-g"], timeout=30, env=_pinned_npm_environment(npm)
    )
    lines = [line.strip() for line in completed.stdout.splitlines() if line.strip()]
    if len(lines) != 1:
        raise InstallError("npm root -g returned an ambiguous path.")
    return Path(lines[0]).expanduser().resolve(strict=True)


def _discover_codex(requested: Path | None, npm: Path) -> Path:
    root = _npm_root(npm)
    machine = platform.machine().lower()
    mapping = {
        "x86_64": ("codex-linux-x64", "x86_64-unknown-linux-musl"),
        "amd64": ("codex-linux-x64", "x86_64-unknown-linux-musl"),
        "aarch64": ("codex-linux-arm64", "aarch64-unknown-linux-musl"),
        "arm64": ("codex-linux-arm64", "aarch64-unknown-linux-musl"),
    }
    if machine not in mapping:
        raise InstallError(f"Unsupported Linux architecture: {machine}")
    package, triple = mapping[machine]
    root_package = root / "@openai" / "codex"
    platform_package = root_package / "node_modules" / "@openai" / package
    expected = platform_package / "vendor" / triple / "bin" / "codex"
    if not expected.is_file():
        raise InstallError(
            f"Missing {package} for this Linux host ({machine}). "
            "Install the global Codex CLI with npm for this architecture."
        )
    expected = _canonical_file(expected, "npm-native Codex executable")
    supported: list[Path] = []
    for candidate in root_package.rglob("codex"):
        if candidate.is_symlink() or not candidate.is_file():
            continue
        relative = str(candidate.relative_to(root_package)).replace("\\", "/")
        if re.fullmatch(
            r"node_modules/@openai/codex-linux-x64/vendor/"
            r"x86_64-unknown-linux-musl/bin/codex"
            r"|node_modules/@openai/codex-linux-arm64/vendor/"
            r"aarch64-unknown-linux-musl/bin/codex",
            relative,
        ):
            supported.append(candidate.resolve())
    if len(supported) != 1 or supported[0] != expected:
        raise InstallError("The global npm package must contain exactly one supported native Codex binary.")
    package_json = _read_json(root_package / "package.json", "Codex npm package")
    platform_json = _read_json(platform_package / "package.json", "Codex platform npm package")
    version = package_json.get("version")
    if (
        package_json.get("name") != "@openai/codex"
        or platform_json.get("name") != "@openai/codex"
        or not isinstance(version, str)
        or platform_json.get("version") != f"{version}-linux-{'x64' if 'x64' in package else 'arm64'}"
        or _version_tuple(version) < MINIMUM_CODEX_VERSION
    ):
        raise InstallError("The global Codex npm package layout or version is invalid.")
    if requested is not None and _canonical_file(requested, "Requested Codex executable") != expected:
        raise InstallError("The requested Codex path is not the unique global npm-native executable.")
    completed = _run(
        [expected, "--version"], timeout=20, env=_pinned_npm_environment(npm)
    )
    if _version_tuple(completed.stdout.strip()) != _version_tuple(version):
        raise InstallError("Codex package and native executable versions differ.")
    return expected


def _load_module(path: Path, name: str) -> ModuleType:
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise InstallError(f"Could not load immutable runtime: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    try:
        spec.loader.exec_module(module)
    except Exception as error:
        raise InstallError(f"Immutable runtime could not be loaded: {path}") from error
    return module


def _validate_full_cli_trust(guard_path: Path, codex_path: Path) -> Mapping[str, Any]:
    guard = _load_module(guard_path, f"codex_reset_guard_install_{uuid.uuid4().hex}")
    helper = getattr(guard, "validate_linux_cli_trust", None)
    if not callable(helper):
        raise InstallError("The guard does not provide Linux npm provenance validation.")
    try:
        result = helper(codex_path)
    except Exception as error:
        # The pinned guard may come from an earlier release. Only show known
        # diagnostics and never pass subprocess output or paths to the user.
        if isinstance(error, getattr(guard, "NpmVerificationError", ())):
            hint = {
                "install": "Cannot install the verification copy of Codex CLI. "
                           "Check access to https://registry.npmjs.org/ and free space.",
                "audit": "npm audit signatures failed. Check registry access and the npm installation.",
                "evidence": "npm did not return the required attestations. "
                            "Use npm 11.12.0 or later with --include-attestations.",
            }.get(error.stage)
            if hint:
                raise InstallError(hint) from error
        raise InstallError("Codex npm provenance validation failed.") from error
    if not isinstance(result, Mapping):
        raise InstallError("Codex npm provenance validation returned an invalid result.")
    required = {"path", "version", "sha256", "signerSubject"}
    if set(result) != required:
        raise InstallError("Codex npm provenance validation returned an unknown schema.")
    if Path(str(result["path"])).resolve() != codex_path.resolve():
        raise InstallError("Codex npm provenance validation returned another executable.")
    if not re.fullmatch(r"[0-9a-f]{64}", str(result["sha256"])):
        raise InstallError("Codex npm provenance validation returned an invalid hash.")
    if not isinstance(result["signerSubject"], str) or not result["signerSubject"]:
        raise InstallError("Codex npm provenance identity is missing.")
    return result


def _validate_full_cli_trust_pinned(
    guard_path: Path, codex_path: Path, npm: Path, service: bytes | None = None
) -> Mapping[str, Any]:
    # The guard independently resolves npm root -g and compares the exact
    # package with codex_path. Do that check under the actual rendered pins.
    pins = _parse_manager_environment(service) if service is not None else None
    with _pinned_npm_process_environment(npm, pins):
        return _validate_full_cli_trust(guard_path, codex_path)


def _validate_policy_with_manager(manager_path: Path, policy: Mapping[str, Any]) -> None:
    manager = _load_module(
        manager_path, f"codex_reset_manager_install_{uuid.uuid4().hex}"
    )
    validator = getattr(manager, "_validate_policy", None)
    if not callable(validator):
        raise InstallError("The manager does not expose its strict policy validator.")
    try:
        validator(policy)
    except Exception as error:
        raise InstallError("The manager rejected the installed policy schema.") from error


def _time_synchronized() -> None:
    completed = _run(
        ["timedatectl", "show", "-p", "NTPSynchronized", "--value"], timeout=20
    )
    if completed.stdout.strip() != "yes":
        raise InstallError("Linux system time is not synchronized.")


def _unit_quote(value: str | os.PathLike[str]) -> str:
    text = os.fspath(value)
    if not text or any(character in text for character in "\x00\r\n"):
        raise InstallError("A systemd unit argument is empty or contains a control character.")
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%") + '"'


def _unit_scalar_path(value: str | os.PathLike[str]) -> str:
    """Render a path directive accepted by old and new systemd parsers."""
    text = os.fspath(value)
    if (
        not text
        or not text.startswith("/")
        or ".." in text.split("/")
        or any(
            character.isspace()
            or ord(character) < 0x20
            or ord(character) == 0x7F
            or character in "\\\"'%"
            for character in text
        )
    ):
        raise InstallError(
            "A systemd scalar path must be absolute and contain no whitespace, "
            "control characters, quotes, backslashes, or percent signs."
        )
    return text


def _runtime_npm(runtime: RuntimeFiles) -> Path:
    if runtime.npm is None:
        raise InstallError("The Linux manager runtime has no pinned npm launcher.")
    return runtime.npm


def _manager_pins(runtime: RuntimeFiles) -> dict[str, str]:
    npm = _runtime_npm(runtime)
    pins = {"CODEX_HOME": str(runtime.codex_home), "CODEX_RESET_NPM": str(npm),
            "PATH": _deterministic_path(npm)}
    # Derive the prefix from the selected global package, including npmrc
    # and launcher defaults. Do not persist arbitrary interactive npm options.
    for package in runtime.codex.parents:
        if package.parts[-4:] == ("lib", "node_modules", "@openai", "codex"):
            pins["NPM_CONFIG_PREFIX"] = str(package.parents[3])
            break
    return pins


def _manager_service(runtime: RuntimeFiles, layout: Layout) -> bytes:
    assert runtime.manager is not None
    pins = _manager_pins(runtime)
    home = pins.pop("CODEX_HOME")
    npm_environment = " ".join(_unit_quote(f"{key}={value}") for key, value in pins.items())
    unset = "UnsetEnvironment=npm_config_prefix\n" if "NPM_CONFIG_PREFIX" in pins else ""
    arguments = " ".join(
        _unit_quote(item)
        for item in (
            runtime.python,
            "-I",
            runtime.manager,
            "--root",
            layout.root,
            "sync",
            "--scheduled",
        )
    )
    return (
        "[Unit]\n"
        "Description=Codex usage-limit reset manager synchronization\n\n"
        "[Service]\n"
        "Type=oneshot\n"
        f"ExecStart={arguments}\n"
        f"WorkingDirectory={_unit_scalar_path(layout.root)}\n"
        f"Environment={_unit_quote('CODEX_HOME=' + home)}\n"
        f"Environment={npm_environment}\n"
        f"{unset}"
        "UMask=0077\n"
        "NoNewPrivileges=yes\n"
        # A changed CLI may require a full npm provenance audit followed by a
        # child one-shot installation, with cleanup headroom on either path.
        "TimeoutStartSec=30min\n"
    ).encode()


def _manager_timer() -> bytes:
    # Anchor the first check to this activation. The user manager may have
    # started hours ago, including when setup repairs an elapsed timer.
    return (
        "[Unit]\n"
        "Description=Check Codex usage-limit resets every 30 minutes\n\n"
        "[Timer]\n"
        "OnActiveSec=1min\n"
        "OnUnitActiveSec=30min\n"
        "Persistent=true\n"
        "AccuracySec=1s\n"
        "RandomizedDelaySec=0\n"
        "WakeSystem=false\n"
        f"Unit={MANAGER_SERVICE}\n\n"
        "[Install]\n"
        "WantedBy=timers.target\n"
    ).encode()


def _consume_service(runtime: RuntimeFiles, layout: Layout, manifest: Path) -> bytes:
    arguments = " ".join(
        _unit_quote(item)
        for item in (
            runtime.python,
            "-I",
            runtime.guard,
            "run",
            "--manifest",
            manifest,
            "--live",
        )
    )
    return (
        "[Unit]\n"
        "Description=Use one exact Codex usage-limit reset\n"
        "RefuseManualStart=yes\n\n"
        "[Service]\n"
        "Type=oneshot\n"
        f"ExecStart={arguments}\n"
        f"WorkingDirectory={_unit_scalar_path(layout.root)}\n"
        f"Environment={_unit_quote('PATH=' + LIVE_SYSTEM_PATH)}\n"
        "Restart=no\n"
        "TimeoutStartSec=10min\n"
        "UMask=0077\n"
        "NoNewPrivileges=yes\n"
    ).encode()


def _parse_utc(value: object, field: str) -> dt.datetime:
    if not isinstance(value, str) or not re.fullmatch(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", value):
        raise InstallError(f"Manifest {field} is not strict UTC.")
    try:
        return dt.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=UTC)
    except ValueError as error:
        raise InstallError(f"Manifest {field} is invalid.") from error


def _consume_timer(service_name: str, trigger: dt.datetime) -> bytes:
    calendar = trigger.astimezone(UTC).strftime("%Y-%m-%d %H:%M:%S UTC")
    return (
        "[Unit]\n"
        "Description=Schedule one exact Codex usage-limit reset\n\n"
        "[Timer]\n"
        f"OnCalendar={calendar}\n"
        "Persistent=true\n"
        "RemainAfterElapse=true\n"
        "AccuracySec=1s\n"
        "RandomizedDelaySec=0\n"
        "WakeSystem=false\n"
        f"Unit={service_name}\n\n"
        "[Install]\n"
        "WantedBy=timers.target\n"
    ).encode()


def _systemctl(*arguments: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    result = _run(["systemctl", "--user", *arguments], timeout=30, check=check)
    # These queries use nonzero exit codes for ordinary negative answers.
    # Even with check=False require the matching machine-readable answer.
    if arguments[0] == "is-enabled":
        expected = {"enabled": 0, "enabled-runtime": 0, "disabled": 1}
    elif arguments[0] == "is-active":
        expected = {"active": 0, "inactive": 3, "failed": 3}
    else:
        return result
    if expected.get(result.stdout.strip()) != result.returncode:
        raise InstallError(f"Cannot confirm {arguments[0]} for {arguments[-1]}.")
    return result


def _unit_activity(name: str) -> str | None:
    """None means systemd explicitly reported an absent, inactive unit."""
    result = _systemctl(
        "show", "--no-pager", "--property=LoadState", "--property=ActiveState",
        name, check=False,
    )
    lines = sorted(result.stdout.splitlines())
    if not result.stderr.strip():
        if result.returncode in (0, 4) and lines == ["ActiveState=inactive", "LoadState=not-found"]:
            return None
        if (result.returncode == 0 and len(lines) == 2 and lines[1] == "LoadState=loaded"
                and lines[0].startswith("ActiveState=")):
            return lines[0].removeprefix("ActiveState=")
    raise InstallError(f"Cannot confirm the systemd state of {name}.")


def _unit_state(name: str) -> UnitState:
    activity = _unit_activity(name)
    if activity is None:
        return UnitState(False, False)
    if activity not in {"inactive", "active", "failed"}:
        raise InstallError(f"Cannot confirm the systemd state of {name}.")
    enabled = _systemctl("is-enabled", name, check=False)
    active = _systemctl("is-active", name, check=False)
    if (enabled.stderr.strip() or active.stderr.strip()
            or (active.stdout and active.stdout.strip() != activity)):
        raise InstallError(f"Cannot confirm the systemd state of {name}.")
    return UnitState(enabled.returncode == 0, active.returncode == 0)


def _loaded_unit_properties(name: str) -> dict[str, str]:
    fields = ["LoadState", "FragmentPath", "DropInPaths", "NeedDaemonReload"]
    consume = name.startswith("codex-reset-consume-")
    if consume:
        fields.append("Id")
        if name.endswith(".service"):
            fields.extend(["ActiveState", "MainPID"])
    completed = _systemctl(
        "show", "--no-pager", *(f"--property={field}" for field in fields), name,
    )
    properties: dict[str, str] = {}
    for line in completed.stdout.splitlines():
        if "=" not in line:
            raise InstallError(f"systemd returned invalid metadata for {name}.")
        key, value = line.split("=", 1)
        if key in properties:
            raise InstallError(f"systemd returned duplicate metadata for {name}.")
        properties[key] = value
    if (completed.stderr.strip() or set(properties) != set(fields)
            or any(not properties[field] for field in fields if field not in {"DropInPaths", "FragmentPath"})):
        raise InstallError(f"systemd returned incomplete metadata for {name}.")
    if consume and properties["Id"] != name:
        raise _ReservationChanged("The loaded reservation unit has a different name.")
    if "MainPID" in properties:
        if not re.fullmatch("[0-9]+", properties["MainPID"]):
            raise InstallError("Cannot confirm the reservation service PID.")
        if properties["ActiveState"] not in {"inactive", "failed"} or properties["MainPID"] != "0":
            raise _ReservationChanged(
                "The reservation service has not stopped. Wait for it to finish and retry setup."
            )
    return properties


def _validate_loaded_unit(name: str, path: Path, expected: bytes) -> None:
    properties = _loaded_unit_properties(name)
    if (
        properties["LoadState"] != "loaded"
        or Path(properties["FragmentPath"]).resolve() != path.resolve()
        or properties["DropInPaths"] != ""
        or properties["NeedDaemonReload"] != "no"
        or path.is_symlink()
        or path.read_bytes() != expected
    ):
        error = _ReservationChanged if name.startswith("codex-reset-consume-") else InstallError
        raise error(f"Loaded systemd unit contract differs from the installed file: {name}")


def _restore_unit_state(name: str, state: UnitState) -> None:
    current = _unit_state(name)
    if current.enabled != state.enabled:
        _systemctl("enable" if state.enabled else "disable", name)
    if current.active != state.active:
        _systemctl("start" if state.active else "stop", name)
    if _unit_state(name) != state:
        raise InstallError(f"Could not restore the systemd state of {name}.")


def _wait_manager_inactive(
    *,
    timeout: float = 30.0,
    now: Any = time.monotonic,
    sleeper: Any = time.sleep,
) -> None:
    deadline = now() + timeout
    # A Type=oneshot service is "activating" while ExecStart is running.
    # is-active --quiet alone reports that state as inactive.
    while True:
        active = _unit_activity(MANAGER_SERVICE)
        if active in {None, "inactive", "failed"}:
            return
        if not active:
            raise InstallError("Cannot confirm the ManagerSync service state.")
        if now() >= deadline:
            raise InstallError(
                "ManagerSync is still running; retry the update after it finishes."
            )
        sleeper(0.1)


@contextlib.contextmanager
def _installer_locks(layout: Layout) -> Iterator[None]:
    import fcntl

    streams = []
    try:
        for filename in ("controller.lock", "dispatch.lock"):
            path = layout.state / filename
            stream = path.open("a+b")
            if path.stat().st_size == 0:
                stream.write(b"0")
                stream.flush()
            try:
                fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as error:
                stream.close()
                raise InstallError(f"Another process owns {filename}.") from error
            streams.append(stream)
        yield
    finally:
        for stream in reversed(streams):
            with contextlib.suppress(OSError):
                fcntl.flock(stream.fileno(), fcntl.LOCK_UN)
            stream.close()


def _assert_parent_locks_held(layout: Layout) -> None:
    """Prove child mode was called inside the controller's lock ordering."""
    import fcntl

    for filename in ("controller.lock", "dispatch.lock"):
        path = layout.state / filename
        if not path.is_file():
            raise InstallError(f"Manager child mode requires an owned {filename}.")
        with path.open("a+b") as stream:
            try:
                fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                continue
            else:
                fcntl.flock(stream.fileno(), fcntl.LOCK_UN)
                raise InstallError(f"Manager child mode requires an owned {filename}.")


def _manifest_inventory(layout: Layout) -> list[tuple[Path, dict[str, Any]]]:
    return [(path.resolve(), value) for path, value in _iter_manifests(layout)]


def _reservation_names(directory: Path) -> list[str]:
    # glob can silently yield no entries on a read error. Only an absent
    # directory on a fresh installation is evidence of an empty inventory.
    try:
        try:
            directory.lstat()
        except FileNotFoundError:
            return []
        return os.listdir(directory)
    except OSError as error:
        raise InstallError(f"Cannot list {directory}. Check folder permissions and try again.") from error


def _iter_manifests(layout: Layout) -> Iterator[tuple[Path, dict[str, Any]]]:
    # Stream every file in order. Callers resolve only the paths they keep
    # or compare, so state-only scans avoid walking every parent per file.
    names = _reservation_names(layout.manifests)
    names.sort(key=os.path.normcase)
    for name in names:
        if not os.path.normcase(name).endswith(".json"):
            continue
        path = layout.manifests / name
        if path.is_symlink():
            raise InstallError("A reservation manifest must not be a symbolic link.")
        manifest = _read_json(path, "Manifest", manifest=True)
        state = manifest.get("state")
        if not isinstance(state, str):
            raise InstallError(f"Manifest state is invalid: {path}")
        yield path, manifest


def _has_nonterminal_manifest(layout: Layout) -> bool:
    # Do not short-circuit: an invalid later file must still block setup.
    found = False
    for _, manifest in _iter_manifests(layout):
        if manifest["state"] not in TERMINAL_STATES:
            found = True
    return found


def _tracked_one_shot(
    layout: Layout, current: object
) -> tuple[Path, dict[str, Any], str, Path] | None:
    active = referenced = None
    active_count = 0
    for path, value in _iter_manifests(layout):
        if value["state"] not in TERMINAL_STATES:
            active_count += 1
            active = path.resolve(), value
        elif isinstance(current, Mapping) and value.get("jobId") == current.get("jobId"):
            resolved = path.resolve()
            if str(resolved) == current.get("manifestPath"):
                referenced = resolved, value
    if active_count > 1:
        raise InstallError("More than one nonterminal manifest exists.")
    if active is not None:
        path, manifest = active
    else:
        # A failed pre-dispatch check can acquire a retired Python pin during
        # bootstrap. A disarm can have completed without stopping its timer.
        if not isinstance(current, Mapping):
            return None
        if referenced is None:
            raise InstallError("The current reservation is missing or changed.")
        path, manifest = referenced
        execution = manifest.get("execution")
        failed_check = (manifest["state"] == "FAILED" and isinstance(execution, Mapping)
                        and execution.get("failureCode") in {
                            "PRE_DISPATCH_CLI_VALIDATION", "PRE_DISPATCH_TASK_CONTRACT",
                            "PRE_DISPATCH_ACCOUNT_MISMATCH", "PRE_DISPATCH_INVENTORY_INVALID",
                        })
        if not failed_check and manifest["state"] not in {"DISARMED", "INDETERMINATE"}:
            return None
        if not path.name.startswith("managed-") and manifest.get("task") == {"name": None}:
            return None
    task = manifest.get("task")
    task_name = task.get("name") if isinstance(task, Mapping) else None
    if not isinstance(task_name, str) or CONSUME_UNIT_RE.fullmatch(task_name) is None:
        raise InstallError("The active manifest has an invalid Linux timer name.")
    service_path = layout.unit_dir / (task_name.removesuffix(".timer") + ".service")
    if not service_path.is_file() or service_path.is_symlink():
        raise InstallError("The active one-shot service is incomplete.")
    return path, manifest, task_name, service_path


def _reservation_sha256(path: Path) -> str:
    if path.suffix == ".json":
        return hashlib.sha256(_manifest_bytes(path)).hexdigest()
    return _sha256(path)


def _reservation_files(
    path: Path, manifest: Mapping[str, Any], task_name: str, service_path: Path,
) -> dict[Path, str]:
    try:
        job = uuid.UUID(str(manifest["jobId"])).hex
        credit = manifest["target"]["creditIdSha256"]
        trigger = _parse_utc(manifest["schedule"]["triggerAtUtc"], "triggerAtUtc")
    except (KeyError, TypeError, ValueError) as error:
        raise InstallError("The reservation is incomplete.") from error
    if (not isinstance(credit, str) or not re.fullmatch("[0-9a-f]{64}", credit)
            or task_name != f"codex-reset-consume-{credit[:12]}-{job[:8]}.timer"
            or (path.name.startswith("managed-") and path.name != f"managed-{job}.json")):
        raise _ReservationChanged("The timer does not match the reservation.")
    timer_path = service_path.with_name(task_name)
    expected_timer = _consume_timer(service_path.name, trigger)
    if _snapshot(timer_path).data != expected_timer:
        raise _ReservationChanged("The reservation timer definition changed.")
    files = {path: _reservation_sha256(path), timer_path: hashlib.sha256(expected_timer).hexdigest(),
             service_path: _sha256(service_path)}
    marker = path.with_suffix(".json.cancel")
    if marker.is_symlink():
        raise _ReservationChanged("The cancellation record is not a regular file.")
    if marker.exists():
        if _read_json(marker, "Cancellation").get("jobId") != manifest.get("jobId"):
            raise _ReservationChanged("The cancellation record belongs to a different job.")
        files[marker] = _sha256(marker)
    return files


def _check_reservation_home(path: Path, manifest: Mapping[str, Any], home: Path) -> None:
    if manifest["state"] in TERMINAL_STATES or not path.name.startswith("managed-"):
        return
    pin = manifest.get("runtime")
    if not isinstance(pin, Mapping) or pin.get("codexHome") != str(home):
        raise InstallError(
            "The active reservation uses a different CODEX_HOME. Keep its original home, "
            "wait for it to finish or run codex-reset-manager pause before changing homes."
        )


def _active_manifest_snapshot(
    layout: Layout, runtime: RuntimeFiles, current: object = None, *, checking_hold: bool = False
) -> tuple[dict[Path, str], dict[str, UnitState]]:
    tracked = _tracked_one_shot(layout, current)
    if tracked is None:
        return {}, {}
    path, manifest, task_name, service_path = tracked
    _check_reservation_home(path, manifest, runtime.codex_home)
    terminal = manifest["state"] in TERMINAL_STATES
    # Never switch runtimes underneath a still-armed user timer.
    service = _snapshot(service_path).data
    retired = None
    if terminal:
        # Old launchers are evidence only. Never probe a retired interpreter.
        words = _exec_start(service)
        if len(words) != 7 or not Path(words[0]).is_absolute():
            raise _ReservationChanged("The retired one-shot service command is invalid.")
        retired = dataclasses.replace(
            runtime, python=Path(words[0]),
            guard=_require_installed_runtime(words[2], layout.runners, "codex_reset_guard"),
        )
        if service != _consume_service(retired, layout, path):
            raise _ReservationChanged("The retired one-shot service changed.")
    elif service != _consume_service(runtime, layout, path):
        _, reason = _plan_python_recovery(layout, runtime, path, manifest, service_path)
        raise InstallError(
            f"{reason} Nothing was cancelled. Run setup again with the same options and "
            "--pause-and-replace-python to cancel this reservation, pause automatic use "
            f"and install with {runtime.python}. After setup, run codex-reset-manager "
            "enable to schedule again."
        )
    files = _reservation_files(*tracked)
    if not terminal and path.with_suffix(".json.cancel") in files:
        raise InstallError("The reservation has a pending cancellation.")
    state = _unit_state(task_name)
    # A failed guard may have lost the bus during disable --now. Only the
    # initial hold check may inspect that state, never the commit or rollback.
    if retired is not None and checking_hold and manifest["state"] == "FAILED" and state.active:
        _installed_manager(layout, runtime, retired.python, retired.guard)
    elif manifest["state"] != "INDETERMINATE" and state != UnitState(not terminal, not terminal):
        raise InstallError("The reservation timer is not in its expected state.")
    _verify_reservation_units(files)
    return files, {task_name: state}


def _exec_start(data: bytes) -> list[str]:
    """Return the ExecStart words of a unit, or an empty list if it is unclear."""
    try:
        lines = [
            line.removeprefix("ExecStart=")
            for line in data.decode("utf-8").splitlines()
            if line.startswith("ExecStart=")
        ]
        words = shlex.split(lines[0], posix=True) if len(lines) == 1 else []
    except ValueError:
        return []
    return [word.replace("%%", "%") for word in words]


def _check_manager_root(layout: Layout, words: Sequence[str], source: str) -> None:
    if (len(words) != 5 or words[1] != "-I" or words[3] != "--root"
            or not Path(words[0]).is_absolute() or not Path(words[4]).is_absolute()):
        raise InstallError(f"Cannot verify the existing {source} command.")
    root, manager = Path(words[4]), Path(words[2])
    if root != layout.root:
        raise InstallError(
            f"Requested installation root {layout.root} differs from the existing {source} "
            f"root {root}. If the service and wrapper agree, retry setup with "
            f"--install-root {shlex.quote(str(root))}. Otherwise restore the matching launchers first."
        )
    if (manager.parent != layout.runners or manager.resolve() != manager
            or not re.fullmatch(r"codex_reset_manager-[0-9a-f]{64}\.py", manager.name)):
        raise InstallError(f"The installed codex_reset_manager path is not valid for "
                           f"{layout.root} ({source}: {manager}).")


def _check_other_reservations(layout: Layout) -> None:
    """An older setup could move both launchers while leaving a live job behind."""
    batch: list[tuple[str, str, Path]] = []
    for name in _reservation_names(layout.unit_dir):
        if not name.startswith("codex-reset-consume-") or not name.endswith(".service"):
            continue
        service = layout.unit_dir / name
        timer = service.with_suffix(".timer").name
        if not CONSUME_UNIT_RE.fullmatch(timer):
            continue
        words = _exec_start(_snapshot(service).data)
        if len(words) != 7 or words[3:5] != ["run", "--manifest"] or words[-1] != "--live":
            raise InstallError(f"Cannot verify the installation root of {service.name}.")
        manifest = Path(words[5])
        if manifest.parent == layout.manifests:
            continue
        if (not manifest.is_absolute() or manifest.parent.name != "manifests"
                or not re.fullmatch(r"managed-[0-9a-f]{32}\.json", manifest.name)
                or manifest.resolve() != manifest):
            raise InstallError(f"Unexpected reservation path for {service.name}: {manifest}")
        batch.append((timer, service.name, manifest))
        if len(batch) == 64:
            _check_other_batch(layout, batch)
            batch.clear()
    if batch:
        _check_other_batch(layout, batch)


def _stopped_previous_units(names: list[str], *, timer: bool) -> set[str]:
    """Return stopped units only after a complete, unaliased systemd reply."""
    pending = set(names)
    if not 1 <= len(names) <= 64 or len(pending) != len(names):
        raise InstallError("Invalid previous reservation unit list.")
    field, expected = ("UnitFileState", "disabled") if timer else ("MainPID", "0")
    fields = {"Id", "LoadState", "ActiveState", field}
    result = _systemctl("show", "--no-pager", *(f"--property={key}" for key in sorted(fields)), *names)
    if result.returncode or result.stderr:
        raise InstallError("Cannot confirm previous reservation unit states.")
    stopped = set()
    for block in result.stdout.removesuffix("\n").split("\n\n"):
        row: dict[str, str] = {}
        for line in block.splitlines():
            key, sep, value = line.partition("=")
            if not sep or key in row or not value:
                raise InstallError("Invalid previous reservation unit properties.")
            row[key] = value
        if set(row) != fields or row["Id"] not in pending or row["LoadState"] != "loaded":
            raise InstallError("Cannot confirm a loaded unit for every previous reservation.")
        pending.remove(row["Id"])
        if row["ActiveState"] in {"inactive", "failed"} and row[field] == expected:
            stopped.add(row["Id"])
    if pending:
        raise InstallError("Missing previous reservation unit states.")
    return stopped


def _check_other_batch(layout: Layout, batch: Sequence[tuple[str, str, Path]]) -> None:
    timers = _stopped_previous_units([timer for timer, _, _ in batch], timer=True)
    # Preserve the original order and stop at the first live timer. Its
    # service and manifest cannot establish that the reservation is safe.
    names = []
    for timer, name, _ in batch:
        if timer not in timers:
            break
        names.append(name)
    services = _stopped_previous_units(names, timer=False) if names else set()
    for timer, name, manifest in batch:
        # A later sync may have disabled the foreign timer without revoking
        # consent. A stopped task is harmless only after the job itself ended.
        if timer in timers and name in services:
            if not manifest.exists():
                continue
            if manifest.is_symlink() or not manifest.is_file():
                raise InstallError(f"Unexpected reservation file: {manifest}")
            _safe_linux_owner(manifest.stat(), "Previous reservation")
            job = _read_json(manifest, "Previous reservation", manifest=True)
            if job.get("armed") is False and job.get("state") in TERMINAL_STATES:
                continue
        other = manifest.parent.parent
        raise InstallError(
            f"Setup for {layout.root} cannot manage the reservation {timer} at {other}. "
            "The current wrapper cannot pause it. Verify that previous installation, then "
            "pause it explicitly from the source directory with "
            f"python3 -I codex_reset_manager.py --root {shlex.quote(str(other))} pause "
            "and confirm the reservation has stopped before retrying setup."
        )


def _check_installation_root(layout: Layout) -> None:
    """The two user-wide launchers must never silently change installations."""
    service_path = layout.unit_dir / MANAGER_SERVICE
    service = _snapshot(service_path)
    wrapper = _snapshot(layout.wrapper)
    if service.exists:
        words = _exec_start(service.data)
        if words[-2:] != ["sync", "--scheduled"]:
            raise InstallError("Cannot verify the existing ManagerSync command.")
        _check_manager_root(layout, words[:-2], "ManagerSync")
        directives = [line for line in service.data.splitlines()
                      if line.partition(b"=")[0].strip() in {b"ExecStart", b"WorkingDirectory"}]
        if directives != [
            ("ExecStart=" + " ".join(map(_unit_quote, words))).encode(),
            f"WorkingDirectory={_unit_scalar_path(layout.root)}".encode(),
        ]:
            raise InstallError(f"ManagerSync does not consistently reference {layout.root}.")
        # A verified interrupted publication reloads the unit before discovery.
        # Even an explicit --npm-path must not bypass the loaded unit check.
        if not (layout.state / "install-reload.json").exists():
            _validate_loaded_unit(MANAGER_SERVICE, service_path, service.data)
    elif _unit_activity(MANAGER_SERVICE) is not None:
        raise InstallError(f"ManagerSync is loaded without its expected file: {service_path}")
    if wrapper.exists:
        try:
            script = wrapper.data.decode("utf-8").splitlines()
            command = shlex.split(script[-1]) if script else []
        except ValueError as error:
            raise InstallError("Cannot verify the existing manager wrapper.") from error
        if (command[:1] != ["exec"] or command[-1:] != ["$@"]
                or script[-1] != f'exec {shlex.join(command[1:-1])} "$@"'
                or any(line.lstrip().startswith("exec ") for line in script[:-1])):
            raise InstallError("Cannot verify the existing manager wrapper.")
        _check_manager_root(layout, command[1:-1], "manager wrapper")

    _check_other_reservations(layout)
    policy_path = layout.state / "policy.json"
    if not (_snapshot(policy_path).exists or service.exists or wrapper.exists):
        return
    policy = _read_json(policy_path, "Manager policy")
    current = policy.get("currentJob")
    pins = [
        (policy.get("runtimeGuard"), layout.runners, "uses a different guard"),
        (policy.get("runtimeInstaller"), layout.installers, "install_linux path is not valid"),
    ]
    if current is not None:
        if not isinstance(current, Mapping):
            raise InstallError("Invalid manager policy reservation.")
        pins.append((current.get("manifestPath"), layout.manifests, "references a different reservation"))
    for value, directory, reason in pins:
        if (not isinstance(value, str) or Path(value).parent != directory
                or Path(value).resolve() != Path(value)):
            raise InstallError(f"Manager policy for {layout.root} {reason}: {value}.")


def _service_stopped(name: str) -> bool:
    shown = _systemctl(
        "show", "--no-pager", "--property=ActiveState", "--property=MainPID", name
    ).stdout.split()
    return sorted(shown) in (
        ["ActiveState=failed", "MainPID=0"],
        ["ActiveState=inactive", "MainPID=0"],
    )


def _require_installed_runtime(value: object, directory: Path, stem: str) -> Path:
    """Accept only an unmodified content-addressed file of this installation."""
    path = Path(str(value))
    match = re.fullmatch(re.escape(stem) + r"-([0-9a-f]{64})\.py", path.name)
    if path.parent != directory or match is None:
        raise InstallError(f"The installed {stem} path is not valid.")
    _validate_safe_linux_path(path, description=f"The installed {stem}", directory=False)
    if _sha256(path) != match.group(1):
        raise InstallError(f"The installed {stem} was modified.")
    return path


def _installed_manager(
    layout: Layout, runtime: RuntimeFiles, python: Path, guard: Path
) -> tuple[RuntimeFiles, dict[str, Any]]:
    """Prove the installed manager's pins, then pair it with the new Python."""
    service_path = layout.unit_dir / MANAGER_SERVICE
    data = _snapshot(service_path).data
    words = _exec_start(data)
    manager = words[2] if len(words) > 2 else ""
    if words != [
        str(python), "-I", manager, "--root", str(layout.root), "sync", "--scheduled"
    ]:
        raise InstallError("The installed manager does not match this reservation.")
    codex_home = _parse_manager_environment(data)["CODEX_HOME"]
    _validate_loaded_unit(MANAGER_SERVICE, service_path, data)
    policy = _read_json(layout.state / "policy.json", "Manager policy")
    if policy.get("runtimeGuard") != str(guard):
        raise InstallError("The installed manager uses a different guard.")
    installed = RuntimeFiles(
        python=runtime.python,
        codex=runtime.codex,
        codex_home=Path(codex_home),
        guard=_require_installed_runtime(guard, layout.runners, "codex_reset_guard"),
        manager=_require_installed_runtime(manager, layout.runners, "codex_reset_manager"),
        installer=_require_installed_runtime(
            policy.get("runtimeInstaller"), layout.installers, "install_linux"
        ),
        npm=runtime.npm,
    )
    return installed, policy


def _plan_python_recovery(
    layout: Layout,
    runtime: RuntimeFiles,
    manifest_path: Path,
    manifest: Mapping[str, Any],
    service_path: Path,
    resuming: bool = False,
) -> tuple[RuntimeFiles, str]:
    """Check a reservation this setup cannot keep. This changes nothing.

    Only a new cancellation needs proof that Python is unusable. The caller
    verifies a pending cancellation against the original job and both units.
    """
    conflict = (
        "The active reservation uses a different one-shot service. "
        "Wait for it to finish or pause automatic use before updating. "
        "After pausing, run enable again after setup."
    )
    data = _snapshot(service_path).data
    words = _exec_start(data)
    if len(words) < 3:
        raise InstallError(conflict)
    python, guard = Path(words[0]), Path(words[2])
    previous = dataclasses.replace(runtime, python=python, guard=guard)
    if not python.is_absolute() or data != _consume_service(previous, layout, manifest_path):
        raise InstallError(conflict)
    continuing = resuming or manifest["state"] == "DISARMED"
    problem = None if continuing else _pinned_python_problem(python)
    if problem is None and not continuing:
        if guard == runtime.guard:
            conflict += (
                " To keep this reservation, run setup with "
                f"--python-path {shlex.quote(str(python))}."
            )
        raise InstallError(conflict)

    reason = (f"The active reservation needs Python at {python}, which {problem}."
              if problem else "The reservation cancellation is incomplete.")
    try:
        installed, policy = _installed_manager(layout, runtime, python, guard)
        account = policy.get("accountEmailSha256")
        reference = {"jobId": manifest.get("jobId"), "manifestPath": str(manifest_path)}
        if (
            not isinstance(account, str)
            or manifest.get("account") != {"emailSha256": account}
            or policy.get("currentJob") != reference
        ):
            raise InstallError("The manager's account or current reservation is different.")
        if (layout.state / "enrollment.json").exists():
            raise InstallError("The manager was still creating a reservation.")
        execution, schedule = manifest.get("execution"), manifest.get("schedule")
        if (not isinstance(execution, Mapping) or not isinstance(schedule, Mapping)
                or manifest.get("schemaVersion") != 2
                or manifest["state"] not in {"ARMED", "WAITING", "DISPATCHING", "DISARMED"}
                or execution.get("phase") not in {"preDispatch", "postDispatch"}):
            raise InstallError("The active manifest is incomplete.")
        expires = _parse_utc(schedule.get("expiresAtUtc"), "expiresAtUtc")
    except InstallError as error:
        raise InstallError(
            f"{reason} {error} Nothing was cancelled. "
            "Restore that Python, then pause automatic use before updating."
        ) from error
    if not _service_stopped(service_path.name):
        raise InstallError(
            f"{reason} Its service has not stopped. Nothing was cancelled. "
            "Run setup again after it finishes."
        )
    # A lost dispatch may have used the reset. Cancelling it earlier could let
    # the manager schedule the same reset again.
    unused = execution.get("phase") == "preDispatch" and manifest["state"] != "DISPATCHING"
    if not unused and dt.datetime.now(UTC) < expires:
        raise InstallError(
            f"{reason} It may already have used its reset. Nothing was cancelled. "
            f"Run setup again after it expires at {schedule['expiresAtUtc']}."
        )
    return installed, reason


def _replacement_record(
    manifest: Mapping[str, Any], files: Mapping[Path, str], current: object
) -> bytes:
    # The guard changes only state, armed and the terminal execution result.
    binding = {key: value for key, value in manifest.items() if key not in {"state", "armed", "execution"}}
    binding["phase"] = manifest["execution"]["phase"]
    return _json_bytes({
        "currentJob": current,
        "manifestSha256": hashlib.sha256(_json_bytes(binding)).hexdigest(),
        "units": {path.name: digest for path, digest in files.items() if path.suffix in {".timer", ".service"}},
    })


def _unverified(policy: Mapping[str, Any]) -> bool:
    block = policy.get("blocked")
    return isinstance(block, Mapping) and block.get("code") == "INSTALL_TASK_UNVERIFIED"


def _pause_for_python_change(layout: Layout, runtime: RuntimeFiles) -> None:
    """Caller holds controller and dispatch through disarm and verification."""
    pending = layout.state / "python-replacement.json"
    prior = _snapshot(pending)
    policy_path = layout.state / "policy.json"
    policy_before = _snapshot(policy_path)
    policy = _read_json(policy_path, "Manager policy") if policy_before.exists else {}
    current = policy.get("currentJob")
    tracked = _tracked_one_shot(layout, current)
    if prior.exists and tracked and tracked[1]["state"] == "FAILED":
        # The timer fired after consent was withdrawn. Preserve the guard's
        # result and let setup verify both recovery records before publication.
        return
    if prior.exists and _read_json(pending, "Pending cancellation").get("currentJob") != current:
        raise InstallError("The pending cancellation belongs to another reservation.")
    if tracked is None or tracked[1]["state"] in TERMINAL_STATES - {"DISARMED"}:
        if prior.exists:
            raise InstallError("The reservation being cancelled changed. Nothing was cancelled.")
        return
    path, manifest, task_name, service_path = tracked
    _check_reservation_home(path, manifest, runtime.codex_home)
    disarmed = manifest["state"] == "DISARMED"
    stopped = UnitState(False, False)
    if not prior.exists:
        if disarmed and _unit_state(task_name) == stopped:
            return
        if not disarmed and service_path.read_bytes() == _consume_service(runtime, layout, path):
            return
    installed, _ = _plan_python_recovery(layout, runtime, path, manifest, service_path, prior.exists)
    assert installed.manager is not None
    files = _reservation_files(*tracked)
    timer_path = layout.unit_dir / task_name
    marker = path.with_suffix(".json.cancel")
    intent = _replacement_record(manifest, files, current)
    if (prior.exists and prior.data != intent) or (disarmed and (
        policy.get("enabled") is not False or marker not in files or manifest.get("armed") is not False
        or manifest["execution"].get("result") != "DISARMED"
    )):
        raise InstallError("The reservation being cancelled changed. Nothing was cancelled.")
    guard = _load_module(runtime.guard, f"guard_validate_{uuid.uuid4().hex}")
    try:
        guard._validate_manifest(manifest)
    except Exception as error:
        raise InstallError("The reservation could not be validated. Nothing was cancelled.") from error

    # Old managers only support an unconditional pause of *all* active jobs.
    # Save their own schema first, then ask the installed guard to disarm one
    # exact manifest without releasing either lock or re-entering the manager.
    state = _unit_state(task_name)
    _verify_reservation_units(files)
    verification = layout.state / "install-verification.json"
    record = _snapshot(verification)
    if not prior.exists and (_unverified(policy) or record.exists):
        if record.data != _verification_record(files, {task_name: state}):
            raise InstallError("Cannot verify the original reservation. Nothing was cancelled.")
    policy["enabled"] = False
    policy["updatedAtUtc"] = dt.datetime.now(UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
    _validate_policy_with_manager(installed.manager, policy)
    paused = _json_bytes(policy)
    if (_snapshot(policy_path) != policy_before or _snapshot(pending) != prior
            or (layout.state / "enrollment.json").exists()
            or _tracked_one_shot(layout, current) != tracked):
        raise InstallError("Manager state changed before cancellation.")
    try:
        if not prior.exists:
            _atomic_write(pending, intent, 0o600)
        if _snapshot(policy_path) != policy_before or _snapshot(pending).data != intent:
            raise InstallError("manager state changed before cancellation")
        _atomic_write(policy_path, paused, 0o600)
        if (_snapshot(policy_path).data != paused
                or any(item.is_symlink() or _reservation_sha256(item) != digest for item, digest in files.items())):
            raise InstallError("the reservation changed before cancellation")
        if not disarmed:
            _invoke_guard_cli(
                installed, ["disarm", "--manifest", str(path)],
                env=_manager_environment(layout, installed),
            )
        elif state != stopped:
            _systemctl("disable", "--now", task_name)
        ended = _read_json(path, "Cancelled manifest", manifest=True)
        if (ended.get("state") != "DISARMED" or ended.get("armed") is not False
                or not isinstance(ended.get("execution"), Mapping)
                or ended["execution"].get("result") != "DISARMED"
                or not isinstance(ended["execution"].get("terminalAt"), str)
                or ended["execution"].get("phase") != manifest["execution"]["phase"]
                or _replacement_record(ended, files, current) != intent
                or _snapshot(policy_path).data != paused or _snapshot(pending).data != intent
                or _read_json(marker, "Cancellation").get("jobId") != manifest["jobId"]):
            raise InstallError("the reservation is still active")
        _assert_snapshots_unchanged(
            {unit: files[unit] for unit in (timer_path, service_path)}, {task_name: stopped}
        )
        # Match pause's result without asking a legacy manager to select jobs.
        policy["lastResult"] = {
            "state": "DISARMED", "atUtc": ended["execution"]["terminalAt"],
            "expiresAtUtc": ended["schedule"]["expiresAtUtc"], "failureCode": None,
        }
        if _unverified(policy):
            policy["blocked"] = None
        _validate_policy_with_manager(installed.manager, policy)
        if _snapshot(policy_path).data != paused or _read_json(path, "Cancelled manifest", manifest=True) != ended:
            raise InstallError("manager state changed during cancellation")
        confirmed = _json_bytes(policy)
        _atomic_write(policy_path, confirmed, 0o600)
        if _snapshot(policy_path).data != confirmed or _snapshot(pending).data != intent:
            raise InstallError("manager state changed after cancellation")
        if record.exists and _snapshot(verification) == record:
            verification.unlink()
        pending.unlink()
    except (InstallError, OSError) as error:
        raise InstallError(
            f"The reservation could not be confirmed as cancelled ({error}). "
            "Automatic use may already be paused. The installed version was not "
            "replaced. Run the same setup command again."
        ) from error
    print(
        "note: automatic use is paused and the old reservation ended as DISARMED.",
        file=sys.stderr,
    )


def _verify_reservation_units(files: Mapping[Path, str]) -> None:
    for path, digest in files.items():
        if path.suffix in {".timer", ".service"}:
            data = _snapshot(path).data
            if hashlib.sha256(data).hexdigest() != digest:
                raise _ReservationChanged("A reservation unit changed during installation.")
            _validate_loaded_unit(path.name, path, data)


def _assert_snapshots_unchanged(
    snapshots: Mapping[Path, str], states: Mapping[str, UnitState]
) -> None:
    try:
        _verify_reservation_units(snapshots)
        for name, expected in states.items():
            if _unit_state(name) != expected:
                raise _ReservationChanged("A one-shot timer state changed during installation.")
    finally:
        # A slow or unanswered systemd query must not hide new local evidence.
        for path, digest in snapshots.items():
            if path.is_symlink() or not path.is_file() or _reservation_sha256(path) != digest:
                raise _ReservationChanged("A one-shot changed during installation.")
            if path.suffix == ".json":
                marker = path.with_suffix(".json.cancel")
                if marker not in snapshots and (marker.is_symlink() or marker.exists()):
                    raise _ReservationChanged("A cancellation appeared during installation.")


def _manager_environment(layout: Layout, runtime: RuntimeFiles) -> dict[str, str]:
    pins = _manager_pins(runtime)
    environment = {key: value for key, value in os.environ.items()
                   if "NPM_CONFIG_PREFIX" not in pins or key.upper() != "NPM_CONFIG_PREFIX"}
    environment.update(pins)
    environment["CODEX_RESET_MANAGER_ROOT"] = str(layout.root)
    environment["CODEX_RESET_MANAGER_RUNTIME_INSTALLER"] = str(runtime.installer)
    environment["CODEX_RESET_MANAGER_RUNTIME_GUARD"] = str(runtime.guard)
    return environment


def _invoke_manager(
    runtime: RuntimeFiles, layout: Layout, arguments: Sequence[str], *, check: bool = True
) -> subprocess.CompletedProcess[str]:
    if runtime.manager is None:
        raise InstallError("Manager runtime is unavailable.")
    return _run(
        [runtime.python, "-I", runtime.manager, "--root", layout.root, *arguments],
        timeout=180,
        env=_manager_environment(layout, runtime),
        check=check,
    )


def _wrapper(runtime: RuntimeFiles, layout: Layout) -> bytes:
    assert runtime.manager is not None
    pins = _manager_pins(runtime)
    exports = [f"{key}={shlex.quote(value)}" for key, value in pins.items()]
    # Retired Python verification relies on the nine-line wrapper format.
    if "NPM_CONFIG_PREFIX" in pins:
        environment = f"unset npm_config_prefix\nexport {' '.join(exports[:2])}\nexport {' '.join(exports[2:])}"
    else:
        environment = "\n".join("export " + word for word in exports)
    command = " ".join(
        shlex.quote(os.fspath(item))
        for item in (
            runtime.python,
            "-I",
            runtime.manager,
            "--root",
            layout.root,
        )
    )
    missing = (
        f"error: Python is missing: {runtime.python}. "
        "Run sh setup-linux.sh from the source folder to repair this installation."
    )
    return (
        f"#!/bin/sh\n{environment}\n"
        f"if [ ! -x {shlex.quote(str(runtime.python))} ]; then\n"
        f"    printf '%s\\n' {shlex.quote(missing)} >&2\n"
        "    exit 127\n"
        "fi\n"
        f"exec {command} \"$@\"\n"
    ).encode()


def _bootstrap_policy(
    layout: Layout, runtime: RuntimeFiles, original: FileSnapshot
) -> dict[str, Any]:
    # The manager locks and writes its own state directory. Give it a private
    # copy so even a timeout after its save cannot publish uncommitted pins.
    # Jobs resolve to their original paths for the manager's currentJob check.
    with tempfile.TemporaryDirectory(dir=layout.state, prefix=".bootstrap-") as directory:
        root = Path(directory)
        staged = dataclasses.replace(layout, root=root, state=root / "state", manifests=root / "manifests")
        policy_path = staged.state / "policy.json"
        if original.exists:
            _atomic_write(policy_path, original.data, 0o600)
        if os.name == "nt":
            # Windows test hosts can create a junction without symlink privileges.
            import _winapi

            _winapi.CreateJunction(str(layout.manifests), str(staged.manifests))
        else:
            staged.manifests.symlink_to(layout.manifests, target_is_directory=True)
        _invoke_manager(runtime, staged, ["status", "--json", "--install-bootstrap"])
        return _read_json(policy_path, "Manager policy")


def _verification_record(
    files: Mapping[Path, str], states: Mapping[str, UnitState]
) -> bytes:
    return _json_bytes({
        "files": {path.name: digest for path, digest in files.items()},
        "timers": {name: dataclasses.asdict(state) for name, state in states.items()},
    })


def _verified_hold_failure(
    saved: FileSnapshot, policy: Mapping[str, Any], files: Mapping[Path, str],
    states: Mapping[str, UnitState], replacement: FileSnapshot,
) -> bool:
    """Prove the single transition a paused guard can make while setup is away.

    beta.12 saved the full file hashes. Recreate the guard's canonical input
    bytes in memory, leaving every account, target, schedule and runtime pin
    intact. The caller has also verified both loaded units and the service PID.
    """
    current = policy.get("currentJob")
    if not isinstance(current, Mapping) or len(states) != 1 or len(files) != 3:
        return False
    path = Path(current["manifestPath"])
    timer = next(iter(states))
    if (path not in files or not path.name.startswith("managed-")
            or _reservation_sha256(path) != files[path]):
        return False
    manifest = _read_json(path, "Reservation", manifest=True)
    execution = manifest.get("execution")
    account = policy.get("accountEmailSha256")
    if (manifest.get("schemaVersion") != 2 or manifest.get("state") != "FAILED"
            or manifest.get("armed") is not False or manifest.get("jobId") != current.get("jobId")
            or not isinstance(account, str) or manifest.get("account") != {"emailSha256": account}
            or manifest.get("task") != {"name": timer} or not isinstance(execution, Mapping)
            or set(execution) != {"phase", "result", "failureCode", "terminalAt"}
            or execution.get("phase") != "preDispatch" or execution.get("result") != "FAILED"
            or execution.get("failureCode") != "PRE_DISPATCH_TASK_CONTRACT"):
        return False
    _parse_utc(execution.get("terminalAt"), "terminalAt")
    if replacement.exists:
        # A second interruption can leave the new policy's retired Python
        # digest on disk. Only bootstrap may validate it, with the timer off.
        reference = dict(current)
        if "retiredPythonSha256" in reference:
            if states[timer].active:
                return False
            del reference["retiredPythonSha256"]
        if replacement.data != _replacement_record(manifest, files, reference):
            return False
        if not saved.exists or saved.data == _verification_record(files, states):
            return True
    for state in ("ARMED", "WAITING"):
        before = dict(manifest, state=state, armed=True, execution={
            "phase": "preDispatch", "result": None, "failureCode": None, "terminalAt": None,
        })
        data = (json.dumps(before, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode()
        original = {**files, path: hashlib.sha256(data).hexdigest()}
        if saved.data == _verification_record(original, {timer: UnitState(True, True)}):
            return True
    return False


def _recheck_held_reservation(
    layout: Layout, policy: Mapping[str, Any], snapshots: Mapping[Path, FileSnapshot],
    files: Mapping[Path, str], states: dict[str, UnitState],
) -> dict[str, UnitState]:
    saved = snapshots[layout.state / "install-verification.json"]
    replacement = snapshots[layout.state / "python-replacement.json"]
    mismatch = InstallError(
        "Cannot verify the original reservation. Check the saved job and units before retrying setup."
    )
    if (not files or not policy.get("currentJob") or policy.get("enabled") is not False
            or (_unverified(policy) and not saved.exists)):
        raise mismatch
    if not replacement.exists and saved.data == _verification_record(files, states):
        return states
    if not _verified_hold_failure(saved, policy, files, states, replacement):
        raise mismatch

    # Only a verified pre-dispatch failure permits another disable --now.
    # Never restart a failed one-shot, even if publication later rolls back.
    name, state = next(iter(states.items()))
    if not state.active:
        return states
    stopped = {name: UnitState(False, False)}
    try:
        _assert_snapshots_unchanged(files, states)
        if ((layout.state / "enrollment.json").exists()
                or any(_snapshot(path) != original for path, original in snapshots.items())):
            raise InstallError("Manager state changed before stopping the timer.")
        _systemctl("disable", "--now", name)
        _assert_snapshots_unchanged(files, stopped)
    except (InstallError, OSError) as error:
        raise InstallError(
            f"Cannot confirm the failed reservation has stopped ({error}). "
            "Check the systemd user session and retry the same setup command."
        ) from error
    return stopped


def _resume_unit_reload(layout: Layout) -> None:
    """Recover a process exit between replacing unit files and daemon-reload.

    This must precede npm discovery, which rejects a stale loaded service.
    Only the two fixed ManagerSync names are eligible, never a saved path.
    """
    pending = layout.state / "install-reload.json"
    if not pending.exists():
        return
    with _installer_locks(layout):
        original = _snapshot(pending)
        if not original.exists:
            return
        _check_installation_root(layout)
        record = _read_json(pending, "Interrupted unit update")
        for name in (MANAGER_SERVICE, MANAGER_TIMER):
            unit = _snapshot(layout.unit_dir / name)
            digest = hashlib.sha256(unit.data).hexdigest() if unit.exists else None
            expected = record.get(name)
            if not isinstance(expected, list) or len(expected) != 2 or digest not in expected:
                raise InstallError(f"{name} changed after the interrupted update. Refusing to reload.")
        _wait_manager_inactive(timeout=0)
        _systemctl("daemon-reload")
        if _snapshot(pending) == original:
            pending.unlink()


def _rollback_normal_install(
    layout: Layout,
    snapshots: Mapping[Path, FileSnapshot],
    prior_state: UnitState,
    active_files: Mapping[Path, str],
    active_states: Mapping[str, UnitState],
    manager_path: Path,
    written: Mapping[Path, bytes],
    *,
    changed: bool = False,
) -> None:
    """Undo only our own writes, still holding controller then dispatch."""
    policy_path = layout.state / "policy.json"
    errors: list[str] = []
    timer_path = layout.unit_dir / MANAGER_TIMER
    # Undo partial enable --now before removing a first install's unit files.
    if timer_path in written and not snapshots[timer_path].exists:
        try:
            _restore_unit_state(MANAGER_TIMER, prior_state)
        except Exception as error:
            errors.append(f"ManagerSync state: {type(error).__name__}")
    block_code = "INSTALL_ROLLBACK_INCOMPLETE" if changed else None
    try:
        _assert_snapshots_unchanged(active_files, active_states)
    except _ReservationChanged:
        block_code = "INSTALL_ROLLBACK_INCOMPLETE"
    except (InstallError, OSError):
        block_code = block_code or "INSTALL_TASK_UNVERIFIED"
    block_policy = False
    # Restore the old policy last. Until both launchers match the old
    # Python, a restart may still need the staged retired Python digest.
    for path, data in reversed(written.items()):
        try:
            observed = _snapshot(path)
            if observed.data != data and observed != snapshots[path]:
                errors.append(f"{path.name} changed during installation; kept the newer state")
            elif path == policy_path and block_code:
                block_policy = True
            elif observed.data == data:
                _restore(path, snapshots[path])
        except Exception as error:
            errors.append(f"{path.name}: {type(error).__name__}")
    if block_policy:
        # Keep the original pins and job identity, never the staged policy's
        # newer fields. A paused reference is evidence, not permission to run.
        try:
            policy_snapshot = snapshots[policy_path]
            if policy_snapshot.exists:
                safe_policy = json.loads(policy_snapshot.data)
            else:
                safe_policy = _read_json(policy_path, "Partially installed policy")
            if not isinstance(safe_policy, dict):
                raise InstallError("Rollback policy is not an object.")
            timestamp = dt.datetime.now(UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
            safe_policy["enabled"] = False
            # A failed lookup cannot supersede an existing manager block.
            if not safe_policy.get("blocked") or block_code != "INSTALL_TASK_UNVERIFIED":
                safe_policy["blocked"] = {"code": block_code, "atUtc": timestamp}
            safe_policy["updatedAtUtc"] = timestamp
            _validate_policy_with_manager(manager_path, safe_policy)
            rendered = _json_bytes(safe_policy)
            observed = _snapshot(policy_path)
            if observed.data != written[policy_path] and observed != policy_snapshot:
                raise InstallError("The rollback policy changed.")
            _atomic_write(policy_path, rendered, 0o600)
            if policy_path.read_bytes() != rendered:
                raise InstallError("Safe rollback policy readback changed.")
            if block_code == "INSTALL_TASK_UNVERIFIED":
                verification = layout.state / "install-verification.json"
                if not _snapshot(verification).exists:
                    _atomic_write(verification, _verification_record(active_files, active_states), 0o600)
                errors.append("could not verify the one-shot; automation was paused and blocked. "
                              "Restore the systemd connection and run setup again")
            else:
                errors.append("one-shot changed; automation was paused and blocked")
        except Exception as error:
            errors.append(f"safe blocked policy: {type(error).__name__}")
    try:
        if any(path.parent == layout.unit_dir for path in written):
            _systemctl("daemon-reload")
            (layout.state / "install-reload.json").unlink(missing_ok=True)
        if timer_path not in written or snapshots[timer_path].exists:
            _restore_unit_state(MANAGER_TIMER, prior_state)
    except Exception as error:
        errors.append(f"ManagerSync state: {type(error).__name__}")
    if errors:
        raise InstallError("Installation rollback was incomplete: " + "; ".join(errors))


def _install_normal(args: argparse.Namespace) -> dict[str, Any]:
    _require_linux_user_session()
    layout = _resolve_layout(args.install_root)
    _unit_scalar_path(layout.root)
    _check_installation_root(layout)
    _prepare_directories(layout)
    python = _validate_python(args.python_path)
    _resume_unit_reload(layout)
    npm = _select_npm(layout, args.npm_path)
    prefix = _existing_manager_environment(layout).get("NPM_CONFIG_PREFIX") if not args.npm_path else None
    with _pinned_npm_process_environment(npm, {"NPM_CONFIG_PREFIX": prefix} if prefix else None):
        codex = _discover_codex(args.codex_path, npm)
    codex_home = _select_codex_home(layout, args.codex_home)
    _time_synchronized()

    base = Path(__file__).resolve().parent
    source_guard = _canonical_file(args.source_guard or base / "codex_reset_guard.py", "Guard source", suffix=".py")
    source_manager = _canonical_file(args.source_manager or base / "codex_reset_manager.py", "Manager source", suffix=".py")
    source_installer = _canonical_file(Path(__file__), "Installer source", suffix=".py")
    guard = _install_immutable(source_guard, layout.runners, "codex_reset_guard")
    manager = _install_immutable(source_manager, layout.runners, "codex_reset_manager")
    installer = _install_immutable(source_installer, layout.installers, "install_linux")
    runtime = RuntimeFiles(
        python, codex, codex_home, guard, manager, installer, npm=npm
    )

    # A fresh or changed CLI must be proven before it can be pinned into a
    # controller policy.  The immutable guard owns the npm/Sigstore parser.
    expected_service = _manager_service(runtime, layout)
    trusted_cli = _validate_full_cli_trust_pinned(guard, codex, npm, expected_service)

    policy_path = layout.state / "policy.json"
    service_path = layout.unit_dir / MANAGER_SERVICE
    timer_path = layout.unit_dir / MANAGER_TIMER
    enrollment = layout.state / "enrollment.json"
    verification = layout.state / "install-verification.json"
    pending = layout.state / "python-replacement.json"
    paths = (policy_path, service_path, timer_path, layout.wrapper, verification, pending)
    _wait_manager_inactive()
    with _installer_locks(layout):
        _check_installation_root(layout)
        if enrollment.exists():
            raise InstallError("The manager was still creating a reservation.")
        prior_state = _unit_state(MANAGER_TIMER)
        # Cancel before the snapshots so rollback cannot restore old consent.
        if args.pause_and_replace_python:
            _pause_for_python_change(layout, runtime)
        snapshots = {path: _snapshot(path) for path in paths}
        if snapshots[pending].exists and not args.pause_and_replace_python:
            raise InstallError("Cancellation is incomplete. Retry with --pause-and-replace-python.")
        original = snapshots[policy_path]
        previous = _read_json(policy_path, "Manager policy") if original.exists else {}
        current = previous.get("currentJob")
        rechecking = _unverified(previous)
        checking_hold = rechecking or snapshots[verification].exists or snapshots[pending].exists
        active_files, active_states = _active_manifest_snapshot(
            layout, runtime, current, checking_hold=checking_hold
        )
        if checking_hold:
            active_states = _recheck_held_reservation(
                layout, previous, snapshots, active_files, active_states
            )

    policy = _bootstrap_policy(layout, runtime, original)
    if policy.get("runtimeInstaller") != str(installer) or policy.get("runtimeGuard") != str(guard):
        raise InstallError("Manager policy did not pin the installed immutable runtimes.")
    if original.exists:
        if policy.get("enabled") is not previous.get("enabled"):
            raise InstallError("Installation changed the existing automatic-use state.")
    elif policy.get("enabled") is not False:
        raise InstallError("A new Linux installation must start paused.")
    if rechecking:
        policy["blocked"] = None
    timestamp = dt.datetime.now(UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
    policy["approvedCli"] = {
        "codexExe": str(Path(str(trusted_cli["path"])).resolve()),
        "codexVersion": str(trusted_cli["version"]),
        "codexSha256": str(trusted_cli["sha256"]).lower(),
        "signerSubject": str(trusted_cli["signerSubject"]),
        "approvedAtUtc": timestamp,
    }
    policy["updatedAtUtc"] = timestamp
    _validate_policy_with_manager(manager, policy)
    rendered_policy = _json_bytes(policy)
    expected_timer = _manager_timer()
    pending_reload = layout.state / "install-reload.json"
    unit_digests = {
        path.name: [
            hashlib.sha256(snapshots[path].data).hexdigest() if snapshots[path].exists else None,
            hashlib.sha256(data).hexdigest(),
        ]
        for path, data in ((service_path, expected_service), (timer_path, expected_timer))
    }
    written: dict[Path, bytes] = {}

    def commit(path: Path, data: bytes, mode: int) -> None:
        if _snapshot(path) != snapshots[path]:
            raise InstallError(f"{path.name} changed during installation.")
        # An interrupt can arrive immediately after os.replace, before the
        # caller regains control. Rollback checks the actual bytes on disk.
        written[path] = data
        _atomic_write(path, data, mode)

    # Nothing live has been changed during bootstrap. A busy lock, pause or
    # new reservation here must abort without rolling back another writer.
    with _installer_locks(layout):
        if (enrollment.exists() or pending_reload.exists()
                or any(_snapshot(path) != snapshots[path] for path in paths)
                or _active_manifest_snapshot(layout, runtime, current) != (active_files, active_states)
                or _unit_state(MANAGER_TIMER) != prior_state):
            raise InstallError("Manager state changed during installation. Retry setup.")
        try:
            if prior_state.active:
                _systemctl("stop", MANAGER_TIMER)
            _wait_manager_inactive(timeout=0)
            commit(policy_path, rendered_policy, 0o600)
            if policy_path.read_bytes() != rendered_policy:
                raise InstallError("Manager policy readback differs from the committed bytes.")
            _validate_policy_with_manager(manager, _read_json(policy_path, "Manager policy"))
            _atomic_write(pending_reload, _json_bytes(unit_digests), 0o600)
            commit(service_path, expected_service, 0o600)
            commit(timer_path, expected_timer, 0o600)
            commit(layout.wrapper, _wrapper(runtime, layout), 0o700)
            _systemctl("daemon-reload")
            _validate_loaded_unit(MANAGER_SERVICE, service_path, expected_service)
            _validate_loaded_unit(MANAGER_TIMER, timer_path, expected_timer)
            _systemctl("enable", "--now", MANAGER_TIMER)
            if _unit_state(MANAGER_TIMER) != UnitState(enabled=True, active=True):
                raise InstallError("ManagerSync timer was not enabled and active.")
            _assert_snapshots_unchanged(active_files, active_states)
            if _snapshot(policy_path).data != rendered_policy:
                raise InstallError("Manager policy changed during installation.")
            if any(_snapshot(path) != snapshots[path] for path in (verification, pending)):
                raise InstallError("Setup recovery records changed during installation.")
            pending_reload.unlink()
            for path in (verification, pending):
                if snapshots[path].exists:
                    path.unlink()
        except BaseException as error:
            _rollback_normal_install(
                layout,
                snapshots,
                prior_state,
                active_files,
                active_states,
                manager,
                written,
                changed=isinstance(error, _ReservationChanged),
            )
            raise

    return {
        "installRoot": str(layout.root),
        "managerTimer": MANAGER_TIMER,
        "managerRuntime": str(manager),
        "guardRuntime": str(guard),
        "automaticUse": "paused" if not policy["enabled"] else "enabled",
    }


def _strict_child_policy(layout: Layout, installer: Path, guard: Path, codex: Path) -> dict[str, Any]:
    policy = _read_json(layout.state / "policy.json", "Manager policy")
    if policy.get("enabled") is not True or policy.get("blocked") is not None:
        raise InstallError("Child enrollment requires enabled, unblocked automatic operation.")
    if Path(str(policy.get("runtimeInstaller", ""))).resolve() != installer.resolve():
        raise InstallError("Executing installer does not match the policy runtime pin.")
    if Path(str(policy.get("runtimeGuard", ""))).resolve() != guard.resolve():
        raise InstallError("Guard runtime does not match the policy runtime pin.")
    approved = policy.get("approvedCli")
    if not isinstance(approved, Mapping) or set(approved) != {
        "codexExe",
        "codexVersion",
        "codexSha256",
        "signerSubject",
        "approvedAtUtc",
    }:
        raise InstallError("Manager policy has no valid approved CLI pin.")
    if Path(str(approved["codexExe"])).resolve() != codex.resolve():
        raise InstallError("Child Codex path differs from the approved CLI pin.")
    signer = str(approved["signerSubject"])
    signer_match = re.fullmatch(
        r"npm-provenance:repo=openai/codex;workflow=\.github/workflows/rust-release\.yml;"
        r"tag=rust-v(?P<version>\d+\.\d+\.\d+);commit=[0-9a-f]{40}",
        signer,
    )
    approved_version = str(approved["codexVersion"]).removeprefix("codex-cli ")
    if (
        signer_match is None
        or signer_match.group("version") != approved_version
        or re.fullmatch(r"\d+\.\d+\.\d+", approved_version) is None
        or not re.fullmatch(r"[0-9a-f]{64}", str(approved["codexSha256"]))
    ):
        raise InstallError("The cached npm provenance identity is not canonical.")
    _parse_utc(approved["approvedAtUtc"], "approvedAtUtc")
    return policy


def _observe_approved_cli(guard: ModuleType, policy: Mapping[str, Any], codex: Path) -> None:
    helper = getattr(guard, "observe_cli_pin", None)
    if not callable(helper):
        raise InstallError("The guard does not provide the Linux CLI pin observer.")
    try:
        observed = helper(codex)
    except Exception as error:
        raise InstallError("The approved Codex binary could not be observed.") from error
    if not isinstance(observed, Mapping):
        raise InstallError("The CLI pin observer returned an invalid result.")
    approved = policy["approvedCli"]
    expected = {
        "path": str(Path(str(approved["codexExe"])).resolve()),
        "version": str(approved["codexVersion"]),
        "sha256": str(approved["codexSha256"]).lower(),
    }
    actual = {
        "path": str(Path(str(observed.get("path", ""))).resolve()),
        "version": str(observed.get("version", "")),
        "sha256": str(observed.get("sha256", "")).lower(),
    }
    if actual != expected:
        raise InstallError("The Codex CLI no longer matches its approved policy pin.")


def _invoke_guard_cli(
    runtime: RuntimeFiles, arguments: Sequence[str], *, timeout: float = 120, check: bool = True,
    env: Mapping[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    return _run(
        [runtime.python, "-I", runtime.guard, *arguments],
        timeout=timeout,
        check=check,
        env=env,
    )


def _install_child(args: argparse.Namespace) -> dict[str, Any]:
    _require_linux_user_session()
    if not all((args.install_root, args.python_path, args.codex_path, args.runtime_guard)):
        raise InstallError(
            "--manager-child-only requires --install-root, --python-path, --codex-path, and --runtime-guard."
        )
    layout = _resolve_layout(args.install_root)
    _unit_scalar_path(layout.root)
    _assert_parent_locks_held(layout)
    _prepare_directories(layout)
    npm = _require_child_npm_context(layout)
    inherited_codex_home = _validate_codex_home(
        Path(os.environ.get("CODEX_HOME", Path.home() / ".codex"))
    )
    pinned_codex_home = _existing_codex_home_pin(layout)
    if pinned_codex_home is None or inherited_codex_home != _validate_codex_home(pinned_codex_home):
        raise InstallError("Child CODEX_HOME differs from the ManagerSync environment pin.")
    python = _validate_python(args.python_path)
    if python.resolve() != Path(sys.executable).resolve():
        raise InstallError("Child installer must run under the explicitly pinned Python runtime.")
    codex = _discover_codex(args.codex_path, npm)
    guard_path = _canonical_file(args.runtime_guard, "Immutable guard", suffix=".py")
    installer = _canonical_file(Path(__file__), "Executing installer", suffix=".py")
    if guard_path.parent != layout.runners or installer.parent != layout.installers:
        raise InstallError("Child mode requires content-addressed installed runtimes.")
    if re.fullmatch(r"codex_reset_guard-[0-9a-f]{64}\.py", guard_path.name) is None:
        raise InstallError("Guard is not an immutable content-addressed runtime.")
    if re.fullmatch(r"install_linux-[0-9a-f]{64}\.py", installer.name) is None:
        raise InstallError("Installer is not an immutable content-addressed runtime.")
    if _sha256(guard_path) != guard_path.stem.rsplit("-", 1)[1] or _sha256(installer) != installer.stem.rsplit("-", 1)[1]:
        raise InstallError("A content-addressed runtime hash does not match its filename.")

    policy = _strict_child_policy(layout, installer, guard_path, codex)
    guard = _load_module(guard_path, f"codex_reset_guard_child_{uuid.uuid4().hex}")
    _observe_approved_cli(guard, policy, codex)
    _time_synchronized()
    if _has_nonterminal_manifest(layout):
        raise InstallError("A nonterminal one-shot already exists.")

    selection = _read_json(layout.state / "enrollment.json", "Manager selection")
    try:
        pending_id = uuid.UUID(str(selection["jobId"]))
    except (KeyError, ValueError) as error:
        raise InstallError("Invalid enrollment ID.") from error
    if pending_id.version != 4 or selection.get("accountEmailSha256") != policy.get("accountEmailSha256"):
        raise InstallError("Enrollment account or job ID changed.")
    manifest_path = layout.manifests / f"managed-{pending_id.hex}.json"
    if manifest_path.exists():
        raise InstallError("Enrollment already exists.")
    runtime = RuntimeFiles(
        python, codex, inherited_codex_home, guard_path, None, installer, npm=npm
    )
    task_name: str | None = None
    service_name: str | None = None
    try:
        # The guard internally validates the already-approved pin without
        # exposing a command-line trust bypass.  This seam is intentionally
        # callable only in this in-process, policy-validated child path.
        enroll = getattr(guard, "enroll_with_approved_cli_pin", None)
        try:
            codex_home = inherited_codex_home
            if callable(enroll):
                enroll(
                    codex_path=codex,
                    codex_home=codex_home,
                    manifest_path=manifest_path,
                    approved_pin=dict(policy["approvedCli"]),
                )
            else:
                internal_enroll = getattr(guard, "_enroll", None)
                if not callable(internal_enroll):
                    raise InstallError("The guard does not provide approved-pin enrollment.")
                internal_enroll(
                    codex,
                    codex_home,
                    manifest_path,
                    force=False,
                    trusted_binary_info=dict(policy["approvedCli"]),
                )
        except Exception as error:
            if isinstance(error, InstallError):
                raise
            raise InstallError("Guard enrollment failed.") from error
        manifest = _read_json(manifest_path, "Enrolled manifest", manifest=True)
        if manifest.get("armed") is not False or manifest.get("state") != "UNARMED":
            raise InstallError("Enrollment did not produce one unarmed manifest.")
        target = manifest.get("target")
        schedule = manifest.get("schedule")
        if not isinstance(target, Mapping) or not isinstance(schedule, Mapping):
            raise InstallError("Enrolled manifest schema is incomplete.")
        credit_hash = str(target.get("creditIdSha256", ""))
        job_id = uuid.UUID(str(manifest.get("jobId", "")))
        if (job_id != pending_id or target != selection.get("target")
                or manifest.get("account") != {"emailSha256": policy["accountEmailSha256"]}):
            raise InstallError("Enrollment does not match the selected reset.")
        if not re.fullmatch(r"[0-9a-f]{64}", credit_hash):
            raise InstallError("Enrolled target hash is invalid.")
        trigger = _parse_utc(schedule.get("triggerAtUtc"), "triggerAtUtc")
        cutoff = _parse_utc(schedule.get("cutoffAtUtc"), "cutoffAtUtc")
        if cutoff <= trigger or trigger <= dt.datetime.now(UTC) + dt.timedelta(minutes=10):
            raise InstallError("Less than ten minutes remain before the one-shot trigger.")
        base_name = f"codex-reset-consume-{credit_hash[:12]}-{job_id.hex[:8]}"
        task_name = base_name + ".timer"
        service_name = base_name + ".service"
        timer_path = layout.unit_dir / task_name
        service_path = layout.unit_dir / service_name
        if timer_path.exists() or service_path.exists():
            raise InstallError("The derived one-shot systemd unit already exists.")
        _atomic_write(service_path, _consume_service(runtime, layout, manifest_path), 0o600)
        _atomic_write(timer_path, _consume_timer(service_name, trigger), 0o600)
        _systemctl("daemon-reload")
        _validate_loaded_unit(
            service_name,
            service_path,
            _consume_service(runtime, layout, manifest_path),
        )
        _validate_loaded_unit(
            task_name,
            timer_path,
            _consume_timer(service_name, trigger),
        )
        _systemctl("enable", "--now", task_name)
        if _unit_state(task_name) != UnitState(enabled=True, active=True):
            raise InstallError("The one-shot timer was not enabled and active.")
        validate_contract = getattr(guard, "_validate_scheduled_task_contract", None)
        if not callable(validate_contract):
            raise InstallError("The guard does not provide the Linux task contract validator.")
        try:
            validate_contract(task_name, manifest_path, manifest)
        except Exception as error:
            raise InstallError("The guard rejected the loaded one-shot task contract.") from error
        _invoke_guard_cli(
            runtime,
            ["arm", "--manifest", str(manifest_path), "--task-name", task_name],
        )
        armed = _read_json(manifest_path, "Armed manifest", manifest=True)
        if armed.get("armed") is not True or armed.get("state") != "ARMED":
            raise InstallError("The guard did not arm the one-shot manifest.")
        if armed.get("task", {}).get("name") != task_name:
            raise InstallError("The armed manifest did not pin the exact timer unit.")
        return {
            "manifestPath": str(manifest_path.resolve()),
            "taskName": task_name,
            "jobId": str(job_id),
        }
    except Exception as installation_error:
        cleanup_errors: list[str] = []
        if task_name:
            try:
                _systemctl("disable", "--now", task_name, check=False)
                if _unit_state(task_name) != UnitState(enabled=False, active=False):
                    raise InstallError("the partial timer remained enabled or active")
            except Exception as error:
                cleanup_errors.append(f"timer cleanup: {type(error).__name__}")
        if manifest_path.exists():
            try:
                disarmed = _invoke_guard_cli(
                    runtime,
                    ["disarm", "--manifest", str(manifest_path)],
                    check=False,
                )
                manifest_after = _read_json(manifest_path, "Disarmed manifest", manifest=True)
                if disarmed.returncode != 0 or manifest_after.get("state") != "DISARMED":
                    raise InstallError("the partial manifest did not become DISARMED")
            except Exception as error:
                cleanup_errors.append(f"manifest disarm: {type(error).__name__}")
        # Preserve the manifest and disabled unit files as an audit record.
        try:
            _systemctl("daemon-reload")
        except Exception as error:
            cleanup_errors.append(f"daemon reload: {type(error).__name__}")
        if cleanup_errors:
            raise InstallError(
                "Child installation failed and cleanup was incomplete: "
                + "; ".join(cleanup_errors)
            ) from installation_error
        raise


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Install the Codex usage-limit auto-reset manager for systemd --user"
    )
    parser.add_argument("--version", action="version", version=f"%(prog)s {APP_VERSION}")
    parser.add_argument("--manager-child-only", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--install-root", type=Path)
    parser.add_argument("--python-path", type=Path)
    parser.add_argument("--npm-path", type=Path)
    parser.add_argument("--codex-path", type=Path)
    parser.add_argument("--codex-home", type=Path)
    parser.add_argument("--source-guard", type=Path)
    parser.add_argument("--source-manager", type=Path)
    parser.add_argument(
        "--pause-and-replace-python",
        action="store_true",
        help="if the active reservation's Python is missing or changed, cancel that "
        "reservation, pause automatic use and install with the new Python",
    )
    parser.add_argument("--runtime-guard", type=Path, help=argparse.SUPPRESS)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    try:
        if args.manager_child_only:
            if (
                args.source_guard is not None
                or args.source_manager is not None
                or args.npm_path is not None
                or args.pause_and_replace_python
            ):
                raise InstallError(
                    "Child mode does not accept source runtime paths, --npm-path "
                    "or --pause-and-replace-python."
                )
            result = _install_child(args)
        else:
            if args.runtime_guard is not None:
                raise InstallError("--runtime-guard is reserved for child mode.")
            result = _install_normal(args)
        print(json.dumps(result, separators=(",", ":"), sort_keys=True))
        return 0
    except InstallError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
