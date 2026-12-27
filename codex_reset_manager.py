#!/usr/bin/env python3
"""Small, fail-closed controller and UI for Codex usage-limit-reset one-shot jobs.

The manager is deliberately incapable of using a reset.  It may inspect the
account through the guard's read-only compatibility probe, disarm an existing
one-shot job, and ask the installer to create another one-shot job.
"""

from __future__ import annotations

import argparse
import contextlib
import copy
import ctypes
import hashlib
import importlib.util
import json
import os
import queue
import re
import shlex
import shutil
import stat
import subprocess
import sys
import sysconfig
import threading
import time
import uuid
import xml.etree.ElementTree as ET
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from pathlib import Path
from types import ModuleType
from typing import Any, Callable, Iterator, Mapping, NoReturn, Protocol, Sequence


UTC = timezone.utc
APP_VERSION = "3.0.0-beta.14"
REMOVED_BEFORE_DISPATCH = "REMOVED_BEFORE_DISPATCH"
POLICY_SCHEMA_VERSION = 1
MANIFEST_MAX_BYTES = 256 * 1024
MINIMUM_SCHEDULE_MARGIN_SECONDS = 600
TASK_START_LEAD_SECONDS = 345
WINDOWS_START_LEAD = 525
INSUFFICIENT_LEAD_TIME = "INSUFFICIENT_LEAD_TIME"
EARLIER_TOO_LATE = "EARLIER_TOO_LATE"
# A later clock, CLI or bus failure cannot prove that a lost reservation
# inventory is consistent again. Keep the stop through enable and refresh.
INVENTORY_HOLDS = {
    EARLIER_TOO_LATE, "QUARANTINED_CREDIT_REAPPEARED",
    "MANIFESTS_UNREADABLE", "MANIFEST_INVALID", "CURRENT_JOB_MISSING",
}
REPLACEMENT_PREFIX = "REPLACE_EARLY_"
WAITING_FOR_PREVIOUS = "WAITING_FOR_PREVIOUS"
SKIPPED_BEFORE_ENROLLMENT = "SKIPPED_BEFORE_ENROLLMENT"
# These outcomes keep the ID quarantined but need no expiry wait once absent.
RELEASE_ON_ABSENCE = {"SUCCEEDED", REMOVED_BEFORE_DISPATCH, SKIPPED_BEFORE_ENROLLMENT}
# Only these reasons originate from a candidate rejected before enrollment.
NEW_CREDIT_TOO_LATE = {INSUFFICIENT_LEAD_TIME, "EARLIER_CREDIT_TOO_LATE"}
LEAD_TIME_QUARANTINE_REASONS = NEW_CREDIT_TOO_LATE | {"CLI_CHANGED_TOO_LATE"}
TERMINAL_STATES = {
    "SUCCEEDED",
    "NO_ACTION",
    "FAILED",
    "INDETERMINATE",
    "DISARMED",
    "CLEANED",
    "SUPERSEDED_CLI",
}

_UI_TONE_COLORS = {
    "neutral": "#202124",
    "positive": "#067647",
    "info": "#175CD3",
    "warning": "#B54708",
    "danger": "#B42318",
    "muted": "#667085",
}
_UI_POSITIVE_TEXT = {"On", "Compatible", "Synchronized", "Corrected locally", "SUCCEEDED", "Scheduled"}
_UI_INFO_TEXT = {"Preparing", "Waiting safely"}
_UI_WARNING_TEXT = {"Needs attention", "NO_ACTION"}
_UI_DANGER_TEXT = {"FAILED", "INDETERMINATE"}
_UI_MUTED_TEXT = {
    "Paused",
    "Not checked",
    "No reservation",
    "No history",
    "Checking...",
    "PENDING",
    "DISARMED",
    "CLEANED",
    "CANCELLED",
    "CANCEL_REQUESTED",
}


def _ui_tone_for_text(value: object) -> str:
    """Return a supplemental visual tone without changing status semantics."""
    text = str(value).strip()
    if text in _UI_POSITIVE_TEXT:
        return "positive"
    if text in _UI_INFO_TEXT:
        return "info"
    if text in _UI_WARNING_TEXT:
        return "warning"
    if text in _UI_DANGER_TEXT:
        return "danger"
    if text in _UI_MUTED_TEXT or text.startswith("SUPERSEDED_"):
        return "muted"
    return "neutral"


NONTERMINAL_STATES = {"UNARMED", "ARMED", "WAITING", "DISPATCHING"}
FAILED_CLI_CHECK = "PRE_DISPATCH_CLI_VALIDATION"
FAILED_TASK_CHECK = "PRE_DISPATCH_TASK_CONTRACT"
FAILED_ACCOUNT_CHECK = "PRE_DISPATCH_ACCOUNT_MISMATCH"
FAILED_INVENTORY_CHECK = "PRE_DISPATCH_INVENTORY_INVALID"
FAILURES_REQUIRING_ENABLE = {FAILED_TASK_CHECK, FAILED_ACCOUNT_CHECK, FAILED_INVENTORY_CHECK}
TRANSIENT_PRE_DISPATCH_FAILURES = {
    "PRE_DISPATCH_TIME_SYNC",
    "PRE_DISPATCH_TASK_QUERY_TIMEOUT",
    "PRE_DISPATCH_TASK_QUERY_BUS_UNAVAILABLE",
    "PRE_DISPATCH_RPC_ERROR",
    "PRE_DISPATCH_TRANSPORT_ERROR",
}
SENSITIVE_POLICY_KEYS = {
    "creditid",
    "credit_id",
    "idempotencykey",
    "idempotency_key",
    "email",
    "token",
    "accesstoken",
    "access_token",
    "refreshtoken",
    "refresh_token",
}
WINDOWLESS_SUBPROCESS_FLAGS = (
    subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0
)
UI_LOCK_BUSY_CODE = "MANAGER_UI_ALREADY_RUNNING"
UI_LOCK_FILENAME = "manager-ui.lock"
UI_SHOW_REQUEST_FILENAME = "manager-ui-show-request.json"
UI_READY_FILENAME = "manager-ui-ready.json"
# A second launcher and the existing UI normally exchange this marker within
# 250 ms. Keep the window short so an old local file cannot focus a later UI,
# while tolerating timestamp truncation and a small amount of clock skew.
UI_SHOW_REQUEST_MAX_AGE_SECONDS = 30
UI_SHOW_REQUEST_FUTURE_SKEW_SECONDS = 5


def _manager_console_python() -> Path:
    """Return the validated console interpreter beside this manager runtime."""
    if sys.platform.startswith("linux"):
        try:
            running = Path(sys.executable).resolve(strict=True)
            gil_probe = getattr(sys, "_is_gil_enabled", None)
            gil_enabled = True if not callable(gil_probe) else gil_probe() is True
            version = sys.version_info
        except (OSError, RuntimeError, TypeError, ValueError) as error:
            raise ManagerError("CHILD_INSTALL_FAILED") from error
        if (
            sys.implementation.name != "cpython"
            or version.major != 3
            or version.minor < 11
            or version.releaselevel != "final"
            or sys.prefix != sys.base_prefix
            or sysconfig.get_config_var("Py_GIL_DISABLED") in {1, "1"}
            or not gil_enabled
            or not running.is_file()
        ):
            raise ManagerError("CHILD_INSTALL_FAILED")
        return running
    try:
        running = Path(sys.executable).resolve(strict=True)
        if running.name.casefold() not in {"python.exe", "pythonw.exe"}:
            raise ValueError("unexpected manager executable name")
        runtime_dir = running.parent
        console = (runtime_dir / "python.exe").resolve(strict=True)
        windowless = (runtime_dir / "pythonw.exe").resolve(strict=True)
    except (OSError, RuntimeError, TypeError, ValueError) as error:
        raise ManagerError("CHILD_INSTALL_FAILED") from error
    if (
        not running.is_file()
        or not console.is_file()
        or not windowless.is_file()
        or console.parent != runtime_dir
        or windowless.parent != runtime_dir
        or console.name.casefold() != "python.exe"
        or windowless.name.casefold() != "pythonw.exe"
        or running not in {console, windowless}
    ):
        raise ManagerError("CHILD_INSTALL_FAILED")
    return console


class ManagerError(Exception):
    """A sanitized manager failure carrying a stable UI/automation code."""

    def __init__(self, code: str, message: str | None = None) -> None:
        super().__init__(message or code)
        self.code = code


class PreserveActiveJobError(ManagerError):
    """Keep a verified pinned job in place while the manager reports a block."""


class _ReappearedCredit(ManagerError):
    """All rows were validated, but one belongs to a previously absent reset."""

    def __init__(self, credits: list[Credit]) -> None:
        super().__init__("QUARANTINED_CREDIT_REAPPEARED")
        self.credits = credits


# An unanswered query proves neither a valid nor a changed job.
TASK_QUERY_TIMEOUT = "TASK_QUERY_TIMEOUT"
TASK_QUERY_BUS_UNAVAILABLE = "TASK_QUERY_BUS_UNAVAILABLE"
UNANSWERED_TASK_QUERIES = {TASK_QUERY_TIMEOUT, TASK_QUERY_BUS_UNAVAILABLE}
# Blocks that keep the reservation. Any other block reports a real mismatch.
RESERVATION_KEEPING_BLOCKS = {
    "TIME_NOT_SYNCHRONIZED", "CLI_VALIDATION_FAILED", "CLI_PACKAGE_MISMATCH", *UNANSWERED_TASK_QUERIES
}


def _utc_text(epoch: int | float) -> str:
    return datetime.fromtimestamp(int(epoch), UTC).strftime("%Y-%m-%dT%H:%M:%SZ")


def _utc_epoch(value: str) -> int:
    if not isinstance(value, str) or not value.endswith("Z"):
        raise ManagerError("MANIFEST_INVALID")
    try:
        return int(datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=UTC).timestamp())
    except ValueError as error:
        raise ManagerError("MANIFEST_INVALID") from error


def _platform_identity(value: str) -> str:
    """Normalize identifiers only on Windows, whose task/path checks are caseless."""
    return value.casefold() if os.name == "nt" else value


def _default_root() -> Path:
    explicit = os.environ.get("CODEX_RESET_MANAGER_ROOT")
    if explicit:
        return Path(explicit).expanduser().resolve()
    if sys.platform.startswith("linux"):
        data_home = os.environ.get("XDG_DATA_HOME")
        base = Path(data_home).expanduser() if data_home else Path.home() / ".local" / "share"
        return (base / "codex-usage-limit-auto-reset").resolve()
    local = os.environ.get("LOCALAPPDATA")
    if not local:
        raise ManagerError("LOCALAPPDATA_UNAVAILABLE")
    return (Path(local) / "CodexResetCredit").resolve()


def _atomic_json(path: Path, value: Mapping[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.{uuid.uuid4().hex}.tmp")
    try:
        with temporary.open("w", encoding="utf-8", newline="\n") as stream:
            json.dump(value, stream, ensure_ascii=False, indent=2, sort_keys=True)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        with contextlib.suppress(FileNotFoundError):
            temporary.unlink()


def _read_object(path: Path, code: str, *, manifest: bool = False) -> dict[str, Any]:
    try:
        if manifest:
            with path.open("rb") as stream:
                data = stream.read(MANIFEST_MAX_BYTES + 1)
            if len(data) > MANIFEST_MAX_BYTES:
                raise ManagerError(code)
            value = json.loads(data.decode("utf-8"))
        else:
            value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError) as error:
        raise ManagerError(code) from error
    if not isinstance(value, dict):
        raise ManagerError(code)
    return value


class FileLock:
    """One-byte advisory lock shared by manager processes and the v2 guard."""

    def __init__(self, path: Path, *, busy_code: str, blocking: bool = False) -> None:
        self.path = path
        self.busy_code = busy_code
        self.blocking = blocking
        self.stream: Any = None

    def __enter__(self) -> "FileLock":
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.stream = self.path.open("a+b")
        self.stream.seek(0, os.SEEK_END)
        if self.stream.tell() == 0:
            self.stream.write(b"0")
            self.stream.flush()
        self.stream.seek(0)
        try:
            if os.name == "nt":
                import msvcrt

                mode = msvcrt.LK_LOCK if self.blocking else msvcrt.LK_NBLCK
                msvcrt.locking(self.stream.fileno(), mode, 1)
            else:
                import fcntl

                flags = fcntl.LOCK_EX if self.blocking else fcntl.LOCK_EX | fcntl.LOCK_NB
                fcntl.flock(self.stream.fileno(), flags)
        except OSError as error:
            self.stream.close()
            self.stream = None
            raise ManagerError(self.busy_code) from error
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        if self.stream is None:
            return
        with contextlib.suppress(OSError):
            self.stream.seek(0)
            if os.name == "nt":
                import msvcrt

                msvcrt.locking(self.stream.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                import fcntl

                fcntl.flock(self.stream.fileno(), fcntl.LOCK_UN)
        self.stream.close()
        self.stream = None


class UiInstanceLease:
    """Lifetime UI lock plus a secret-free request channel for an existing UI."""

    def __init__(self, state_dir: Path, *, now: Callable[[], float] = time.time) -> None:
        self.state_dir = state_dir
        self.lock_path = state_dir / UI_LOCK_FILENAME
        self.show_request_path = state_dir / UI_SHOW_REQUEST_FILENAME
        self.ready_path = state_dir / UI_READY_FILENAME
        self.now = now
        self._lock: FileLock | None = None
        self._ready_published = False

    def acquire(self) -> bool:
        lock = FileLock(self.lock_path, busy_code=UI_LOCK_BUSY_CODE)
        try:
            lock.__enter__()
        except ManagerError as error:
            if error.code != UI_LOCK_BUSY_CODE:
                raise
            self.request_show()
            return False
        self._lock = lock
        # A marker left by a process that no longer owns the lock must never
        # surprise a newly started UI.
        for stale_path in (self.show_request_path, self.ready_path):
            with contextlib.suppress(OSError):
                stale_path.unlink()
        return True

    def request_show(self) -> None:
        try:
            _atomic_json(
                self.show_request_path,
                {
                    "schemaVersion": 1,
                    "request": "show",
                    "requestedAtUtc": _utc_text(self.now()),
                    "requestId": str(uuid.uuid4()),
                },
            )
        except OSError as error:
            raise ManagerError("UI_SHOW_REQUEST_FAILED") from error

    def consume_show_request(self) -> bool:
        if not self.show_request_path.is_file():
            return False
        requested = False
        try:
            value = _read_object(self.show_request_path, "UI_SHOW_REQUEST_INVALID")
            if set(value) != {
                "schemaVersion",
                "request",
                "requestedAtUtc",
                "requestId",
            }:
                raise ManagerError("UI_SHOW_REQUEST_INVALID")
            requested_at = _utc_epoch(value.get("requestedAtUtc"))
            request_id_text = value.get("requestId")
            if not isinstance(request_id_text, str):
                raise ManagerError("UI_SHOW_REQUEST_INVALID")
            try:
                request_id = uuid.UUID(request_id_text)
            except (ValueError, AttributeError) as error:
                raise ManagerError("UI_SHOW_REQUEST_INVALID") from error
            age = self.now() - requested_at
            requested = (
                type(value.get("schemaVersion")) is int
                and value["schemaVersion"] == 1
                and value.get("request") == "show"
                and request_id.version == 4
                and str(request_id) == request_id_text
                and -UI_SHOW_REQUEST_FUTURE_SKEW_SECONDS
                <= age
                <= UI_SHOW_REQUEST_MAX_AGE_SECONDS
            )
        except ManagerError:
            requested = False
        finally:
            with contextlib.suppress(OSError):
                self.show_request_path.unlink()
        return requested

    @property
    def ready_published(self) -> bool:
        return self._ready_published

    def publish_ready(self, manager_path: Path) -> None:
        """Publish a secret-free handshake after Explorer accepted the tray icon."""
        if self._lock is None:
            raise ManagerError("UI_READY_WITHOUT_LOCK")
        self.clear_ready()
        try:
            _publish_ui_ready(
                self.state_dir,
                manager_path=manager_path,
                pid=os.getpid(),
                now=self.now,
            )
        except OSError as error:
            self.clear_ready()
            raise ManagerError("UI_READY_PUBLISH_FAILED") from error
        self._ready_published = True

    def clear_ready(self) -> None:
        self._ready_published = False
        with contextlib.suppress(OSError):
            self.ready_path.unlink()

    def release(self) -> None:
        self.clear_ready()
        with contextlib.suppress(OSError):
            self.show_request_path.unlink()
        if self._lock is not None:
            self._lock.__exit__(None, None, None)
            self._lock = None

    def __enter__(self) -> "UiInstanceLease":
        if not self.acquire():
            raise ManagerError(UI_LOCK_BUSY_CODE)
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.release()


@dataclass(frozen=True)
class Job:
    path: Path
    schema_version: int
    job_id: str
    state: str
    armed: bool
    credit_sha256: str
    expires_at: int
    granted_at: int
    reset_type: str
    account_sha256: str
    codex_exe: str
    codex_version: str
    codex_sha256: str
    signer_subject: str
    task_name: str | None
    trigger_at: int
    process_at: int
    phase: str
    result: str | None
    failure_code: str | None
    terminal_at: str | None

    @property
    def terminal(self) -> bool:
        return self.state in TERMINAL_STATES

    @property
    def pre_dispatch(self) -> bool:
        return self.phase == "preDispatch"

    @property
    def failed_before_dispatch(self) -> bool:
        """Only final Linux check failures eligible for verified retirement."""
        return (self.schema_version == 2 and self.state == "FAILED" and not self.armed
                and self.pre_dispatch
                and (self.failure_code == FAILED_CLI_CHECK or self.failure_code in FAILURES_REQUIRING_ENABLE))

    def matches_linux_timer(self) -> bool:
        suffix = f"{self.credit_sha256[:12]}-{uuid.UUID(self.job_id).hex[:8]}"
        return self.task_name == f"codex-reset-consume-{suffix}.timer"


@dataclass(frozen=True)
class Credit:
    credit_sha256: str
    expires_at: int
    granted_at: int
    reset_type: str
    status: str


@dataclass(frozen=True)
class ScheduledTask:
    name: str
    enabled: bool


def _read_job(path: Path) -> Job:
    raw = _read_object(path, "MANIFEST_INVALID", manifest=True)
    try:
        schema = raw["schemaVersion"]
        if type(schema) is not int or schema not in {1, 2, 3}:
            raise ValueError
        job_id = str(uuid.UUID(str(raw["jobId"])))
        state = raw["state"]
        armed = raw["armed"]
        target = raw["target"]
        account = raw["account"]
        runtime = raw["runtime"]
        schedule = raw["schedule"]
        task = raw["task"]
        if state not in TERMINAL_STATES | NONTERMINAL_STATES or type(armed) is not bool:
            raise ValueError
        credit_hash = target["creditIdSha256"]
        account_hash = account["emailSha256"]
        if not re.fullmatch(r"[0-9a-f]{64}", credit_hash):
            raise ValueError
        if not re.fullmatch(r"[0-9a-f]{64}", account_hash):
            raise ValueError
        expires = target["expiresAt"]
        granted = target["grantedAt"]
        if type(expires) is not int or type(granted) is not int:
            raise ValueError
        reset_type = target["resetType"]
        if reset_type != "codexRateLimits":
            raise ValueError
        trigger = _utc_epoch(schedule["triggerAtUtc"])
        process = _utc_epoch(schedule["processAtUtc"])
        if (trigger != expires - (WINDOWS_START_LEAD if schema == 3 else TASK_START_LEAD_SECONDS)
                or process != expires - 300 or _utc_epoch(schedule["cutoffAtUtc"]) != expires - 15
                or _utc_epoch(schedule["expiresAtUtc"]) != expires):
            raise ValueError
        execution = raw.get("execution") if schema >= 2 else None
        if schema >= 2:
            if not isinstance(execution, Mapping):
                raise ValueError
            phase = execution.get("phase")
            result = execution.get("result")
            failure_code = execution.get("failureCode")
            terminal_at = execution.get("terminalAt")
            if phase not in {"preDispatch", "postDispatch"}:
                raise ValueError
            if result is not None and not isinstance(result, str):
                raise ValueError
            if failure_code is not None and not isinstance(failure_code, str):
                raise ValueError
            if failure_code is not None and re.fullmatch(
                r"[A-Z][A-Z0-9_]{2,63}", failure_code
            ) is None:
                raise ValueError
            if terminal_at is not None and not isinstance(terminal_at, str):
                raise ValueError
            if terminal_at is not None:
                try:
                    _utc_epoch(terminal_at)
                except ManagerError as error:
                    raise ValueError from error
            if state in TERMINAL_STATES and (result != state or terminal_at is None):
                raise ValueError
            if state not in TERMINAL_STATES and any(
                item is not None for item in (result, failure_code, terminal_at)
            ):
                raise ValueError
        else:
            phase = "postDispatch" if state in {"DISPATCHING", "SUCCEEDED", "NO_ACTION", "INDETERMINATE"} else "preDispatch"
            result = state if state in TERMINAL_STATES else None
            failure_code = None
            terminal_at = None
        task_name = task.get("name")
        if task_name is not None and not isinstance(task_name, str):
            raise ValueError
        return Job(
            path=path.resolve(),
            schema_version=schema,
            job_id=job_id,
            state=state,
            armed=armed,
            credit_sha256=credit_hash,
            expires_at=expires,
            granted_at=granted,
            reset_type=reset_type,
            account_sha256=account_hash,
            codex_exe=runtime["codexExe"],
            codex_version=runtime["codexVersion"],
            codex_sha256=runtime["codexSha256"],
            signer_subject=runtime["signerSubject"],
            task_name=task_name,
            trigger_at=trigger,
            process_at=process,
            phase=phase,
            result=result,
            failure_code=failure_code,
            terminal_at=terminal_at,
        )
    except (KeyError, TypeError, ValueError) as error:
        raise ManagerError("MANIFEST_INVALID") from error


def _default_policy(now: float) -> dict[str, Any]:
    at = _utc_text(now)
    return {
        "schemaVersion": POLICY_SCHEMA_VERSION,
        "enabled": False,
        "createdAtUtc": at,
        "updatedAtUtc": at,
        "accountEmailSha256": None,
        "currentJob": None,
        "approvedCli": None,
        "runtimeInstaller": None,
        "runtimeGuard": None,
        "blocked": None,
        "quarantine": [],
        "lastResult": None,
        "lastSyncAtUtc": None,
    }


def _validate_policy(policy: Mapping[str, Any]) -> None:
    expected = set(_default_policy(0))
    if set(policy) != expected or policy.get("schemaVersion") != POLICY_SCHEMA_VERSION:
        raise ManagerError("POLICY_INVALID")
    if type(policy.get("enabled")) is not bool:
        raise ManagerError("POLICY_INVALID")
    account = policy.get("accountEmailSha256")
    if account is not None and not re.fullmatch(r"[0-9a-f]{64}", str(account)):
        raise ManagerError("POLICY_INVALID")
    current = policy.get("currentJob")
    if current is not None:
        if not isinstance(current, Mapping):
            raise ManagerError("POLICY_INVALID")
        fields = {"jobId", "manifestPath"}
        if "retiredPythonSha256" in current:
            digest = current["retiredPythonSha256"]
            if not isinstance(digest, str) or not re.fullmatch("[0-9a-f]{64}", digest):
                raise ManagerError("POLICY_INVALID")
            fields.add("retiredPythonSha256")
        if set(current) != fields:
            raise ManagerError("POLICY_INVALID")
        try:
            uuid.UUID(str(current["jobId"]))
        except ValueError as error:
            raise ManagerError("POLICY_INVALID") from error
        if not isinstance(current.get("manifestPath"), str) or not current["manifestPath"]:
            raise ManagerError("POLICY_INVALID")
    approved = policy.get("approvedCli")
    if approved is not None:
        required = {"codexExe", "codexVersion", "codexSha256", "signerSubject", "approvedAtUtc"}
        if not isinstance(approved, Mapping) or set(approved) != required:
            raise ManagerError("POLICY_INVALID")
        if not re.fullmatch(r"[0-9a-fA-F]{64}", str(approved.get("codexSha256"))):
            raise ManagerError("POLICY_INVALID")
    blocked = policy.get("blocked")
    if blocked is not None and (
        not isinstance(blocked, Mapping) or set(blocked) != {"code", "atUtc"}
    ):
        raise ManagerError("POLICY_INVALID")
    if blocked is not None and not re.fullmatch(r"[A-Z][A-Z0-9_]{2,63}", str(blocked.get("code"))):
        raise ManagerError("POLICY_INVALID")
    last_result = policy.get("lastResult")
    if last_result is not None:
        required = {"state", "atUtc", "expiresAtUtc", "failureCode"}
        if not isinstance(last_result, Mapping) or set(last_result) != required:
            raise ManagerError("POLICY_INVALID")
        if not isinstance(last_result.get("state"), str):
            raise ManagerError("POLICY_INVALID")
        failure_code = last_result.get("failureCode")
        if failure_code is not None and not re.fullmatch(r"[A-Z][A-Z0-9_]{2,63}", str(failure_code)):
            raise ManagerError("POLICY_INVALID")
    quarantine = policy.get("quarantine")
    if not isinstance(quarantine, list):
        raise ManagerError("POLICY_INVALID")
    for entry in quarantine:
        required = {
            "creditIdSha256",
            "expiresAt",
            "grantedAt",
            "resetType",
            "reason",
            "firstSeenAtUtc",
            "absentObservedAtUtc",
        }
        if not isinstance(entry, Mapping) or set(entry) != required:
            raise ManagerError("POLICY_INVALID")
        if not re.fullmatch(r"[0-9a-f]{64}", str(entry.get("creditIdSha256"))):
            raise ManagerError("POLICY_INVALID")
        if re.fullmatch(r"[A-Z][A-Z0-9_]{2,63}", str(entry.get("reason"))) is None:
            raise ManagerError("POLICY_INVALID")
    _assert_no_policy_secrets(policy)


def _assert_no_policy_secrets(value: Any, key: str | None = None) -> None:
    if key is not None:
        folded = key.casefold()
        if folded in SENSITIVE_POLICY_KEYS:
            raise ManagerError("POLICY_SECRET_REJECTED")
        if folded == "creditidsha256":
            if not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value):
                raise ManagerError("POLICY_SECRET_REJECTED")
    if isinstance(value, Mapping):
        for child_key, child in value.items():
            _assert_no_policy_secrets(child, str(child_key))
    elif isinstance(value, list):
        for child in value:
            _assert_no_policy_secrets(child)


def _assert_npm_package_matches_binary(binary: Mapping[str, Any]) -> None:
    """Require the global @openai/codex version to match its native binary."""
    try:
        exe = Path(str(binary["path"])).resolve()
        rendered_version = str(binary["version"])
    except KeyError as error:
        raise ManagerError("CLI_VALIDATION_FAILED") from error
    version_match = re.fullmatch(r"codex-cli (\d+\.\d+\.\d+)", rendered_version)
    if version_match is None:
        raise ManagerError("CLI_VALIDATION_FAILED")
    package_roots = [
        parent
        for parent in exe.parents
        if parent.name.casefold() == "codex"
        and parent.parent.name.casefold() == "@openai"
        and (parent / "package.json").is_file()
    ]
    if len(package_roots) != 1:
        raise ManagerError("CLI_PACKAGE_MISMATCH")
    try:
        package = json.loads((package_roots[0] / "package.json").read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ManagerError("CLI_PACKAGE_MISMATCH") from error
    if not isinstance(package, Mapping) or package.get("version") != version_match.group(1):
        raise ManagerError("CLI_PACKAGE_MISMATCH")


class Services(Protocol):
    def validate_cli(
        self,
        expected_account_sha256: str | None,
        approved_cli: Mapping[str, Any] | None = None,
    ) -> Mapping[str, Any]: ...

    def time_status(self) -> str: ...

    def binary_pin_available(self, job: Job) -> bool: ...

    def validate_task(self, job: Job) -> None: ...

    def consume_tasks(self) -> Sequence[ScheduledTask]: ...

    def disable_task(self, task_name: str) -> None: ...

    def disarm(self, job: Job) -> None: ...

    def create_child(self, installer: Path, codex_path: str, runtime_guard: str | None) -> Mapping[str, Any]: ...

    def notify(self, title: str, message: str, level: str) -> bool: ...


class RealServices:
    _guard: ModuleType | None = None

    def __init__(self, root: Path) -> None:
        self.root = root

    def _policy_runtime_guard(self) -> Path | None:
        explicit = os.environ.get("CODEX_RESET_MANAGER_RUNTIME_GUARD")
        if explicit:
            return Path(explicit).expanduser().resolve()
        policy_path = self.root / "state" / "policy.json"
        if policy_path.is_file():
            with contextlib.suppress(Exception):
                value = json.loads(policy_path.read_text(encoding="utf-8"))
                path = value.get("runtimeGuard")
                if isinstance(path, str) and path:
                    return Path(path).resolve()
        canonical = Path(__file__).with_name("codex_reset_guard.py")
        if canonical.is_file():
            return canonical.resolve()
        candidates = sorted(Path(__file__).parent.glob("codex_reset_guard-*.py"))
        return candidates[0].resolve() if len(candidates) == 1 else None

    def _guard_module(self) -> ModuleType:
        if self._guard is not None:
            return self._guard
        path = self._policy_runtime_guard()
        if path is None or not path.is_file():
            raise ManagerError("GUARD_RUNTIME_NOT_FOUND")
        spec = importlib.util.spec_from_file_location("codex_reset_guard_runtime", path)
        if spec is None or spec.loader is None:
            raise ManagerError("GUARD_RUNTIME_NOT_FOUND")
        module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = module
        try:
            spec.loader.exec_module(module)
        except Exception as error:
            raise ManagerError("GUARD_RUNTIME_INVALID") from error
        self._guard = module
        return module

    def validate_cli(
        self,
        expected_account_sha256: str | None,
        approved_cli: Mapping[str, Any] | None = None,
    ) -> Mapping[str, Any]:
        del approved_cli
        guard = self._guard_module()
        try:
            helper = getattr(guard, "validate_cli_compatibility", None)
            if callable(helper):
                result = helper(
                    codex_path=None,
                    codex_home=None,
                    # The controller compares account hashes separately.  A
                    # changed account must not be disguised as a generic CLI
                    # compatibility error, because only the latter may
                    # preserve an already-verified pinned one-shot.
                    expected_account_email_sha256=None,
                )
            else:
                exe = guard._find_native_codex(None)
                guard._validate_cli_schema(exe)
                before = guard._binary_info(exe)
                codex_home = guard._default_codex_home()
                with guard.AppServerTransport(exe, codex_home) as transport:
                    account = guard._account_identity(guard._read_account(transport))
                    rates = guard._read_rate_limits(transport)
                    guard.select_unique_earliest_credit(rates)
                    credits = [
                        {
                            "creditIdSha256": row.id_sha256,
                            "expiresAt": row.expires_at,
                            "grantedAt": row.granted_at,
                            "resetType": row.reset_type,
                            "status": row.status,
                        }
                        for row in guard._credit_records(rates)
                    ]
                after = guard._binary_info(exe)
                if (before.path, before.version, before.sha256) != (after.path, after.version, after.sha256):
                    raise guard.GuardError("binary changed during validation")
                result = {
                    "compatible": True,
                    "binary": {
                        "path": after.path,
                        "version": after.version,
                        "sha256": after.sha256,
                        "signerSubject": after.signer_subject,
                    },
                    "accountEmailSha256": account.email_sha256,
                    "availableCount": len(credits),
                    "credits": credits,
                }
        except Exception as error:
            raise ManagerError("CLI_VALIDATION_FAILED") from error
        if not isinstance(result, Mapping) or result.get("compatible") is not True:
            raise ManagerError("CLI_VALIDATION_FAILED")
        _assert_npm_package_matches_binary(result["binary"])
        return result

    def time_status(self) -> str:
        try:
            guard = self._guard_module()
            if sys.platform == "win32" and hasattr(guard, "VerifiedClock"):
                self.clock = guard.VerifiedClock()
                return self.clock.verify()
            guard._time_status()
            return "synchronized"
        except Exception as error:
            raise ManagerError("TIME_NOT_SYNCHRONIZED") from error

    def binary_pin_available(self, job: Job) -> bool:
        guard = self._guard_module()
        try:
            observed = guard._binary_info(Path(job.codex_exe), verify_signature=False)
        except Exception:
            return False
        return (
            observed.path.casefold() == str(Path(job.codex_exe).resolve()).casefold()
            and observed.version == job.codex_version
            and observed.sha256.casefold() == job.codex_sha256.casefold()
        )

    def validate_task(self, job: Job) -> None:
        if not job.task_name:
            raise ManagerError("TASK_CONTRACT_INVALID")
        try:
            completed = subprocess.run(
                ["schtasks", "/Query", "/TN", job.task_name, "/XML"],
                capture_output=True,
                text=True,
                errors="replace",
                timeout=20,
                check=False,
                creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
            )
            if completed.returncode != 0:
                raise ManagerError("TASK_CONTRACT_INVALID")
            root = ET.fromstring(completed.stdout)
            exec_nodes = [node for node in root.iter() if node.tag.rsplit("}", 1)[-1] == "Exec"]
            if len(exec_nodes) != 1:
                raise ManagerError("TASK_CONTRACT_INVALID")
            arguments = next(
                (
                    child.text.strip()
                    for child in list(exec_nodes[0])
                    if child.tag.rsplit("}", 1)[-1] == "Arguments"
                    and child.text
                    and child.text.strip()
                ),
                None,
            )
            command_text = next(
                (
                    child.text.strip()
                    for child in list(exec_nodes[0])
                    if child.tag.rsplit("}", 1)[-1] == "Command"
                    and child.text
                    and child.text.strip()
                ),
                None,
            )
            match = re.fullmatch(r'"([^"]+)" run --manifest "([^"]+)" --live', arguments or "")
            if match is None:
                raise ManagerError("TASK_CONTRACT_INVALID")
            runner = Path(match.group(1)).resolve()
            manifest_from_task = Path(match.group(2)).resolve()
            task_python = Path(command_text or "").resolve()
            runners_root = (self.root / "runners").resolve()
            manager_python = Path(sys.executable).resolve()
            if (
                manifest_from_task != job.path.resolve()
                or runner.parent != runners_root
                or not runner.is_file()
                or not task_python.is_file()
                or task_python.name.casefold() not in {"python.exe", "pythonw.exe"}
                or task_python.parent != manager_python.parent
            ):
                raise ManagerError("TASK_CONTRACT_INVALID")
            if runner.name != "codex_reset_guard.py":
                digest_match = re.fullmatch(r"codex_reset_guard-([0-9a-f]{64})\.py", runner.name)
                if digest_match is None:
                    raise ManagerError("TASK_CONTRACT_INVALID")
                observed = hashlib.sha256(runner.read_bytes()).hexdigest()
                if observed != digest_match.group(1):
                    raise ManagerError("TASK_CONTRACT_INVALID")
            # Run the task's own immutable validator under the exact Python
            # executable named by the task. This preserves adopted v1
            # python.exe tasks while also accepting windowless pythonw.exe
            # tasks created by newer installers.
            script = (
                "import importlib.util,pathlib,sys;"
                "p=pathlib.Path(sys.argv[1]);"
                "s=importlib.util.spec_from_file_location('task_guard',p);"
                "m=importlib.util.module_from_spec(s);sys.modules['task_guard']=m;s.loader.exec_module(m);"
                "q=pathlib.Path(sys.argv[3]);x=m._load_json(q);m._validate_manifest(x);"
                "m._validate_scheduled_task_contract(sys.argv[2],q,x)"
            )
            validation = subprocess.run(
                [str(task_python), "-I", "-c", script, str(runner), job.task_name, str(job.path)],
                capture_output=True,
                text=True,
                errors="replace",
                timeout=30,
                check=False,
                creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
            )
            if validation.returncode != 0:
                raise ManagerError("TASK_CONTRACT_INVALID")
        except ManagerError:
            raise
        except Exception as error:
            raise ManagerError("TASK_CONTRACT_INVALID") from error

    def consume_tasks(self) -> Sequence[ScheduledTask]:
        powershell = shutil.which("powershell.exe") or shutil.which("pwsh")
        if not powershell:
            raise ManagerError("TASK_ENUMERATION_FAILED")
        script = (
            "$ErrorActionPreference='Stop';"
            "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);"
            "$rows=@(Get-ScheduledTask -TaskPath '\\CodexResetCredit\\' "
            "-ErrorAction SilentlyContinue | Where-Object {$_.TaskName -like 'Consume-*'} | "
            "ForEach-Object {[pscustomobject]@{name=($_.TaskPath+$_.TaskName);"
            "enabled=[bool]$_.Settings.Enabled}});"
            "ConvertTo-Json -InputObject $rows -Compress"
        )
        try:
            completed = subprocess.run(
                [powershell, "-NoProfile", "-NonInteractive", "-Command", script],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=30,
                check=False,
                creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
            )
            if completed.returncode != 0:
                raise ManagerError("TASK_ENUMERATION_FAILED")
            raw = json.loads(completed.stdout.strip() or "[]")
            if not isinstance(raw, list):
                raise ManagerError("TASK_ENUMERATION_FAILED")
            tasks: list[ScheduledTask] = []
            seen: set[str] = set()
            for row in raw:
                if not isinstance(row, Mapping) or set(row) != {"name", "enabled"}:
                    raise ManagerError("TASK_ENUMERATION_FAILED")
                name = row["name"]
                enabled = row["enabled"]
                if (
                    not isinstance(name, str)
                    or re.fullmatch(
                        r"\\CodexResetCredit\\Consume-[^\\]+", name, re.IGNORECASE
                    )
                    is None
                    or type(enabled) is not bool
                    or name.casefold() in seen
                ):
                    raise ManagerError("TASK_ENUMERATION_FAILED")
                seen.add(name.casefold())
                tasks.append(ScheduledTask(name=name, enabled=enabled))
            return tasks
        except ManagerError:
            raise
        except (OSError, subprocess.TimeoutExpired, json.JSONDecodeError) as error:
            raise ManagerError("TASK_ENUMERATION_FAILED") from error

    def disable_task(self, task_name: str) -> None:
        if (
            not isinstance(task_name, str)
            or re.fullmatch(
                r"\\CodexResetCredit\\Consume-[^\\]+", task_name, re.IGNORECASE
            )
            is None
        ):
            raise ManagerError("TASK_DISABLE_FAILED")
        try:
            completed = subprocess.run(
                ["schtasks", "/Change", "/TN", task_name, "/Disable"],
                capture_output=True,
                text=True,
                errors="replace",
                timeout=20,
                check=False,
                creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise ManagerError("TASK_DISABLE_FAILED") from error
        if completed.returncode != 0:
            raise ManagerError("TASK_DISABLE_FAILED")

    def disarm(self, job: Job) -> None:
        try:
            self._guard_module()._disarm(job.path)
        except Exception as error:
            raise ManagerError("DISARM_FAILED") from error

    def create_child(self, installer: Path, codex_path: str, runtime_guard: str | None) -> Mapping[str, Any]:
        pwsh = shutil.which("pwsh")
        if not pwsh:
            raise ManagerError("POWERSHELL_NOT_FOUND")
        manager_python = _manager_console_python()
        env = os.environ.copy()
        if runtime_guard:
            env["CODEX_RESET_MANAGER_RUNTIME_GUARD"] = runtime_guard
        try:
            completed = subprocess.run(
                [
                    pwsh,
                    "-NoProfile",
                    "-NonInteractive",
                    "-File",
                    str(installer),
                    "-ManagerChildOnly",
                    "-PythonPath",
                    str(manager_python),
                    "-CodexPath",
                    codex_path,
                    "-Confirm:$false",
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=180,
                check=False,
                env=env,
                creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise ManagerError("CHILD_INSTALL_FAILED") from error
        if completed.returncode != 0:
            if "TIME_NOT_SYNCHRONIZED" in completed.stderr:
                raise ManagerError("TIME_NOT_SYNCHRONIZED")
            raise ManagerError("CHILD_INSTALL_FAILED")
        for line in reversed(completed.stdout.splitlines()):
            with contextlib.suppress(json.JSONDecodeError):
                parsed = json.loads(line)
                if isinstance(parsed, Mapping):
                    return parsed
        raise ManagerError("CHILD_INSTALL_OUTPUT_INVALID")

    def notify(self, title: str, message: str, level: str) -> bool:
        return _shell_notification(title, message, level)


class LinuxServices(RealServices):
    """systemd user-manager backend for the headless Linux controller."""

    supports_approved_cli_cache = True
    _TASK_PATTERN = r"codex-reset-consume-[0-9a-f]{12}-[0-9a-f]{8}\.timer"
    _BUS_RETRY_DELAYS = (0.25, 0.5)
    _SYNC_TIMER = "codex-reset-manager-sync.timer"
    _SYNC_SERVICE = "codex-reset-manager-sync.service"

    def maintain_logs(self, path: Path, now: int, rendered: str | None = None) -> bool:
        # Use the same pinned guard and lock as the one-shot jobs.
        if rendered is None and not path.parent.is_dir():
            return False
        with contextlib.suppress(ManagerError):
            maintain = getattr(self._guard_module(), "maintain_linux_logs", None)
            if callable(maintain):
                maintain(path, now, rendered)
                return True
        return False

    def validate_cli(
        self,
        expected_account_sha256: str | None,
        approved_cli: Mapping[str, Any] | None = None,
    ) -> Mapping[str, Any]:
        del expected_account_sha256
        guard = self._guard_module()
        helper = getattr(guard, "validate_cli_compatibility", None)
        if not callable(helper):
            raise ManagerError("CLI_VALIDATION_FAILED")
        try:
            result = helper(
                codex_path=None,
                codex_home=None,
                # Account identity changes are classified by Controller after
                # the complete response has passed strict parsing.
                expected_account_email_sha256=None,
                approved_linux_cli=approved_cli,
            )
        except Exception as error:
            raise ManagerError("CLI_VALIDATION_FAILED") from error
        if not isinstance(result, Mapping) or result.get("compatible") is not True:
            raise ManagerError("CLI_VALIDATION_FAILED")
        binary = result.get("binary")
        if not isinstance(binary, Mapping):
            raise ManagerError("CLI_VALIDATION_FAILED")
        _assert_npm_package_matches_binary(binary)
        return result

    def binary_pin_available(self, job: Job) -> bool:
        guard = self._guard_module()
        try:
            helper = getattr(guard, "observe_pinned_cli_pin", None)
            if callable(helper):
                observed = helper(job.codex_exe)
            else:
                helper = getattr(guard, "observe_cli_pin", None)
                if callable(helper):
                    observed = helper(codex_path=job.codex_exe)
                else:
                    fallback = guard._binary_info(
                        Path(job.codex_exe), verify_signature=False
                    )
                    observed = {
                        "path": fallback.path,
                        "version": fallback.version,
                        "sha256": fallback.sha256,
                    }
            path = str(observed["path"])
            version = str(observed["version"])
            sha256 = str(observed["sha256"])
            return (
                Path(path).resolve() == Path(job.codex_exe).resolve()
                and version == job.codex_version
                and sha256 == job.codex_sha256
            )
        except Exception:
            return False

    def _read_systemd(self, query: Callable[[], Any], failure: str, guard: ModuleType | None = None) -> Any:
        """Retry a whole read-only check, discarding any partial inventory."""
        retries = iter(self._BUS_RETRY_DELAYS)
        while True:
            try:
                return query()
            except Exception as error:
                bus = getattr(guard, "SystemdBusUnavailableError", None)
                if ((isinstance(bus, type) and isinstance(error, bus))
                        or (isinstance(error, ManagerError) and error.code == TASK_QUERY_BUS_UNAVAILABLE)):
                    delay = next(retries, None)
                    if delay is None:
                        raise ManagerError(TASK_QUERY_BUS_UNAVAILABLE) from error
                    time.sleep(delay)
                    continue
                if isinstance(error, ManagerError):
                    raise
                for name, code in (
                    ("RetiredPythonError", "RETIRED_PYTHON_UNVERIFIED"),
                    ("SystemdQueryTimeoutError", TASK_QUERY_TIMEOUT),
                    ("SystemdTriggerInProgressError", "TASK_TRIGGER_IN_PROGRESS"),
                    ("SystemdTriggerElapsedError", "PRE_DISPATCH_TRIGGER_ELAPSED"),
                ):
                    kind = getattr(guard, name, None)
                    if isinstance(kind, type) and isinstance(error, kind):
                        raise ManagerError(code) from error
                raise ManagerError(failure) from error

    def validate_task(self, job: Job) -> None:
        if not isinstance(job.task_name, str) or re.fullmatch(self._TASK_PATTERN, job.task_name) is None:
            raise ManagerError("TASK_CONTRACT_INVALID")
        guard = self._guard_module()

        def validate() -> None:
            manifest = guard._load_json(job.path)
            guard._validate_manifest(manifest)
            guard._validate_scheduled_task_contract(job.task_name, job.path, manifest)

        self._read_systemd(validate, "TASK_CONTRACT_INVALID", guard)

    def _sync_units(self) -> dict[str, dict[str, str]]:
        """Read both sync units in one call, independent of the pinned guard."""
        fields = ("Id", "LoadState", "UnitFileState", "ActiveState", "SubState",
                  "NeedDaemonReload", "Result", "Unit")
        try:
            systemctl = shutil.which("systemctl")
            if not systemctl:
                return {}
            result = subprocess.run(
                [systemctl, "--user", "show", "--no-pager", *(f"--property={key}" for key in fields),
                 self._SYNC_TIMER, self._SYNC_SERVICE],
                stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8",
                errors="strict", timeout=10, check=False, creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
                env=dict(os.environ, LC_ALL="C", SYSTEMD_COLORS="0", SYSTEMD_PAGER="cat"),
            )
        except (OSError, UnicodeError, subprocess.SubprocessError):
            return {}
        if result.returncode not in (0, 4) or result.stderr:
            return {}

        # Validate both replies before attributing a problem to either unit.
        units: dict[str, dict[str, str]] = {}
        for block in result.stdout.removesuffix("\n").split("\n\n"):
            row: dict[str, str] = {}
            for line in block.splitlines():
                key, sep, value = line.partition("=")
                if not sep or key in row:
                    return {}
                row[key] = value
            name = row.get("Id", "")
            if name not in (self._SYNC_TIMER, self._SYNC_SERVICE) or name in units:
                return {}
            expected = set(fields) if name == self._SYNC_TIMER else set(fields) - {"Unit"}
            if row.keys() != expected:
                return {}
            if row["LoadState"] == "not-found":
                if (row["ActiveState"], row["SubState"]) != ("inactive", "dead"):
                    return {}
            elif row["LoadState"] != "loaded":
                return {}
            units[name] = row
        # Accept exit status 4 only with an explicit, inactive missing unit.
        if result.returncode and not any(unit["LoadState"] == "not-found" for unit in units.values()):
            return {}
        return units if len(units) == 2 else {}

    def sync_timer_issue(self) -> str | None:
        """Return one actionable doctor issue without changing the schedule."""
        unverified = "SYNC_TIMER_UNVERIFIED"
        units = self._sync_units()
        if not units:
            return unverified

        timer, service = units[self._SYNC_TIMER], units[self._SYNC_SERVICE]
        if timer["LoadState"] == "not-found":
            return "SYNC_TIMER_MISSING"
        if service["LoadState"] == "not-found":
            return "SYNC_SERVICE_MISSING"
        if any(unit["NeedDaemonReload"] == "yes" for unit in units.values()):
            return "SYNC_RELOAD_NEEDED"
        if any(unit["NeedDaemonReload"] != "no" or not all(unit.values()) for unit in units.values()):
            return unverified
        if timer["Unit"] != self._SYNC_SERVICE:
            return "SYNC_TIMER_WRONG_SERVICE"
        if timer["UnitFileState"] == "disabled":
            return "SYNC_TIMER_DISABLED"
        if timer["UnitFileState"] == "enabled-runtime":
            return "SYNC_TIMER_RUNTIME_ONLY"
        if timer["UnitFileState"] != "enabled":
            return unverified
        if timer["ActiveState"] == "failed" or timer["Result"] != "success":
            return "SYNC_TIMER_FAILED"
        if (timer["ActiveState"], timer["SubState"]) == ("inactive", "dead"):
            return "SYNC_TIMER_STOPPED"
        if (timer["ActiveState"], timer["SubState"]) == ("active", "elapsed"):
            return "SYNC_TIMER_ELAPSED"
        if timer["ActiveState"] != "active" or timer["SubState"] not in {"waiting", "running"}:
            return unverified
        # Only the timer requires enablement. Setup supplies a static service.
        if service["UnitFileState"] not in {"static", "disabled", "enabled", "enabled-runtime"}:
            return unverified
        if service["ActiveState"] == "failed" or service["Result"] != "success":
            return "SYNC_SERVICE_FAILED"
        # The oneshot service is normally inactive between timer firings.
        if (service["ActiveState"], service["SubState"]) not in {
            ("inactive", "dead"), ("activating", "start"), ("active", "running"),
        }:
            return unverified
        return None

    def consume_tasks(self) -> Sequence[ScheduledTask]:
        # The pinned runtimeGuard may predate this manager during an upgrade.
        # Keep inventory reads independent of its internal API.
        return self._read_systemd(self._consume_tasks_once, "TASK_ENUMERATION_FAILED")

    def check_other_reservations(self, root: Path, tasks: Sequence[ScheduledTask]) -> None:
        """Do not mistake a disabled foreign timer for revoked consent.

        Use the fixed systemd user directory shared with setup. Only a foreign
        service needs an extra query. Never load its manager or its guard.
        """
        units = Path.home() / ".config" / "systemd" / "user"
        disabled = {task.name for task in tasks if not task.enabled}
        batch: list[tuple[str, str, Path]] = []
        mismatch = "TASK_INVENTORY_MISMATCH"
        try:
            try:
                units.stat()
            except FileNotFoundError:
                return
            for service in units.iterdir():
                if service.suffix != ".service":
                    continue
                timer = service.with_suffix(".timer").name
                if not re.fullmatch(self._TASK_PATTERN, timer):
                    continue
                if service.is_symlink() or not service.is_file():
                    raise ManagerError(mismatch)
                with service.open("rb") as stream:
                    data = stream.read(MANIFEST_MAX_BYTES + 1)
                if len(data) > MANIFEST_MAX_BYTES:
                    raise ManagerError(mismatch)
                line, = (s for s in data.decode("utf-8").splitlines() if s.startswith("ExecStart="))
                command = shlex.split(line.removeprefix("ExecStart="))
                if len(command) != 7 or command[3:5] != ["run", "--manifest"] or command[6] != "--live":
                    raise ManagerError("TASK_CONTRACT_INVALID")
                path = Path(command[5].replace("%%", "%"))
                if path.parent == root / "manifests":
                    continue
                if (timer not in disabled or not path.is_absolute() or path.parent.name != "manifests"
                        or not re.fullmatch(r"managed-[0-9a-f]{32}\.json", path.name)
                        or path.resolve() != path):
                    raise ManagerError(mismatch)
                disabled.remove(timer)
                batch.append((service.name, timer, path))
                if len(batch) == 64:
                    self._check_other_services(batch)
                    batch.clear()
            if batch:
                self._check_other_services(batch)
        except ManagerError:
            raise
        except (OSError, ValueError, RuntimeError) as error:
            raise ManagerError(mismatch) from error

    @staticmethod
    def _show_inventory_units(
        query: Callable[[Sequence[str]], str], names: Sequence[str], field: str, failure: str,
    ) -> dict[str, dict[str, str]]:
        """Match by Id, rejecting aliases, duplicates and partial replies."""
        pending = set(names)
        if not 1 <= len(names) <= 64 or len(pending) != len(names):
            raise ManagerError(failure)
        fields = {"Id", "LoadState", "ActiveState", field}
        output = query(["show", "--no-pager", *(f"--property={key}" for key in sorted(fields)), *names])
        states = {}
        for block in output.removesuffix("\n").split("\n\n"):
            row: dict[str, str] = {}
            for line in block.splitlines():
                key, sep, value = line.partition("=")
                if not sep or key in row or not value:
                    raise ManagerError(failure)
                row[key] = value
            if set(row) != fields or row["Id"] not in pending or row["LoadState"] != "loaded":
                raise ManagerError(failure)
            pending.remove(row["Id"])
            states[row["Id"]] = row
        if pending:
            raise ManagerError(failure)
        return states

    def _check_other_services(self, batch: Sequence[tuple[str, str, Path]]) -> None:
        guard = self._guard_module()
        mismatch = "TASK_INVENTORY_MISMATCH"
        fields = {"Id", "LoadState", "ActiveState", "MainPID"}
        states = None
        # A pinned older guard may only support single-unit reads. Never
        # downgrade to those reads after a failed or partial batch.
        query = getattr(guard, "_systemd_query", None)
        if len(batch) > 1 and callable(query):
            names = [name for name, _, _ in batch]
            states = self._read_systemd(
                lambda: self._show_inventory_units(query, names, "MainPID", mismatch), mismatch, guard,
            )

        for name, timer, path in batch:
            state = states[name] if states is not None else self._read_systemd(
                lambda: guard._systemd_show(name, fields), mismatch, guard,
            )
            # A nonexistent service can also report inactive with PID 0.
            if (set(state) != fields or state["Id"] != name or state["LoadState"] != "loaded"
                    or state["MainPID"] != "0" or state["ActiveState"] not in {"inactive", "failed"}):
                raise ManagerError(mismatch)
            try:
                info = path.lstat()
            except FileNotFoundError:
                continue
            if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                    or (os.name == "posix" and info.st_uid != os.geteuid())):
                raise ManagerError(mismatch)
            previous = _read_job(path)
            if (previous.task_name != timer or previous.armed or not previous.terminal
                    or not previous.matches_linux_timer()):
                raise ManagerError(mismatch)

    def _consume_tasks_once(self) -> list[ScheduledTask]:
        systemctl = shutil.which("systemctl")
        if not systemctl:
            raise ManagerError("SYSTEMD_UNAVAILABLE")
        environment = dict(os.environ, LC_ALL="C", SYSTEMD_COLORS="0", SYSTEMD_PAGER="cat")

        def query(arguments: Sequence[str]) -> str:
            try:
                completed = subprocess.run(
                    [systemctl, "--user", *arguments], capture_output=True, text=True,
                    encoding="utf-8", errors="strict", timeout=20, check=False,
                    env=environment, creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
                )
            except subprocess.TimeoutExpired as error:
                if error.stdout or error.stderr:
                    raise ManagerError("TASK_ENUMERATION_FAILED") from error
                raise ManagerError(TASK_QUERY_TIMEOUT) from error
            # Match the guard's allowlist only on a failed, entirely unanswered read.
            if (completed.returncode == 1 and completed.stdout == ""
                    and re.fullmatch(
                        r"Failed to connect to (?:bus|user scope bus via local transport): "
                        r"(?:Connection refused|Connection reset by peer|Connection timed out)\n?",
                        completed.stderr,
                    )):
                raise ManagerError(TASK_QUERY_BUS_UNAVAILABLE)
            if completed.returncode != 0 or completed.stderr:
                raise ManagerError("TASK_ENUMERATION_FAILED")
            return completed.stdout

        unit_files: dict[str, str] = {}
        loaded: dict[str, str] = {}
        options = ["--type=timer", "--no-legend", "--no-pager", "--plain", "--full"]
        for command in (["list-unit-files"], ["list-units", "--all"]):
            files = command[0] == "list-unit-files"
            observed = unit_files if files else loaded
            for line in query([*command, *options]).splitlines():
                fields = line.split()
                if not fields:
                    continue
                name = fields[0]
                if not name.endswith(".timer") or len(fields) < (2 if files else 4):
                    raise ManagerError("TASK_ENUMERATION_FAILED")
                if not name.startswith("codex-reset-consume-"):
                    continue
                if (not re.fullmatch(self._TASK_PATTERN, name) or name in observed
                        or (files and fields[1] not in {"enabled", "disabled"})
                        or (not files and (fields[1] != "loaded"
                                           or fields[2] not in {"active", "inactive", "failed"}))):
                    raise ManagerError("TASK_ENUMERATION_FAILED")
                observed[name] = fields[1] if files else fields[2]

        tasks: list[ScheduledTask] = []
        ordered = sorted(unit_files.keys() | loaded.keys())
        for start in range(0, len(ordered), 64):
            batch = ordered[start:start + 64]
            states = self._show_inventory_units(query, batch, "UnitFileState", "TASK_ENUMERATION_FAILED")
            for name in batch:
                unit, active = states[name]["UnitFileState"], states[name]["ActiveState"]
                if unit != unit_files.get(name) or active != loaded.get(name, "inactive"):
                    raise ManagerError("TASK_ENUMERATION_FAILED")
                tasks.append(ScheduledTask(name, unit == "enabled" or active == "active"))
        return tasks

    def disable_task(self, task_name: str) -> None:
        if not isinstance(task_name, str) or re.fullmatch(self._TASK_PATTERN, task_name) is None:
            raise ManagerError("TASK_DISABLE_FAILED")
        try:
            disabled = self._guard_module()._disable_task_best_effort(task_name)
        except Exception as error:
            raise ManagerError("TASK_DISABLE_FAILED") from error
        if disabled is not True:
            raise ManagerError("TASK_DISABLE_FAILED")

    def verify_retired(self, job: Job, *, installing: bool = False) -> str | None:
        """A disabled timer alone does not prove its service has stopped."""
        guard = self._guard_module()

        def verify() -> str | None:
            if job.failed_before_dispatch:
                validator = getattr(guard, "_validate_retired_systemd_task_contract", None)
                # A beta.12 service can be verified by the new guard, but the
                # beta.12 validator itself only understands CLI and task failures.
                if not callable(validator) or (
                    getattr(guard, "APP_VERSION", None) == "3.0.0-beta.12"
                    and job.failure_code in {FAILED_ACCOUNT_CHECK, FAILED_INVENTORY_CHECK}
                ):
                    raise ManagerError("GUARD_RUNTIME_OUTDATED")
                manifest = guard._load_json(job.path)
                if installing:
                    return validator(job.task_name, job.path, manifest, installing=True)
                validator(job.task_name, job.path, manifest)
                return
            timer, service = guard._systemd_unit_names(job.task_name)
            timer_state = guard._systemd_show(timer, {"Id", "UnitFileState", "ActiveState"})
            service_state = guard._systemd_show(service, {"Id", "ActiveState", "MainPID"})
            if (timer_state["Id"] != timer or timer_state["UnitFileState"] != "disabled"
                    or timer_state["ActiveState"] not in {"inactive", "failed"}
                    or service_state["Id"] != service or service_state["MainPID"] != "0"
                    or service_state["ActiveState"] not in {"inactive", "failed"}):
                raise ManagerError("DISARM_FAILED")

        failure = "TASK_CONTRACT_INVALID" if job.failed_before_dispatch else "DISARM_FAILED"
        return self._read_systemd(verify, failure, guard)

    def create_child(
        self,
        installer: Path,
        codex_path: str,
        runtime_guard: str | None,
    ) -> Mapping[str, Any]:
        manager_python = _manager_console_python()
        guard_path = (
            Path(runtime_guard).expanduser().resolve()
            if runtime_guard
            else self._policy_runtime_guard()
        )
        try:
            installer_path = installer.expanduser().resolve(strict=True)
            if guard_path is None:
                raise OSError("guard path is missing")
            guard_path = guard_path.resolve(strict=True)
        except (OSError, RuntimeError) as error:
            raise ManagerError("CHILD_INSTALL_FAILED") from error
        if (
            not installer_path.is_file()
            or installer_path.suffix != ".py"
            or not guard_path.is_file()
            or guard_path.suffix != ".py"
        ):
            raise ManagerError("CHILD_INSTALL_FAILED")
        try:
            completed = subprocess.run(
                [
                    str(manager_python),
                    "-I",
                    str(installer_path),
                    "--manager-child-only",
                    "--install-root",
                    str(self.root),
                    "--python-path",
                    str(manager_python),
                    "--codex-path",
                    codex_path,
                    "--runtime-guard",
                    str(guard_path),
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=600,
                check=False,
                creationflags=WINDOWLESS_SUBPROCESS_FLAGS,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise ManagerError("CHILD_INSTALL_FAILED") from error
        if completed.returncode != 0:
            raise ManagerError("CHILD_INSTALL_FAILED")
        for line in reversed(completed.stdout.splitlines()):
            with contextlib.suppress(json.JSONDecodeError):
                parsed = json.loads(line)
                if (
                    isinstance(parsed, Mapping)
                    and set(parsed) == {"manifestPath", "taskName", "jobId"}
                ):
                    return parsed
        raise ManagerError("CHILD_INSTALL_OUTPUT_INVALID")

    def notify(self, title: str, message: str, level: str) -> bool:
        del title, message, level
        return False


def _shell_notification(title: str, message: str, level: str = "info") -> bool:
    """Best-effort Shell_NotifyIconW banner; manager state remains authoritative."""
    if os.name != "nt":
        return False
    hwnd = None
    data = None
    added = False
    try:
        from ctypes import wintypes

        class NOTIFYICONDATAW(ctypes.Structure):
            _fields_ = [
                ("cbSize", wintypes.DWORD),
                ("hWnd", wintypes.HWND),
                ("uID", wintypes.UINT),
                ("uFlags", wintypes.UINT),
                ("uCallbackMessage", wintypes.UINT),
                ("hIcon", wintypes.HICON),
                ("szTip", wintypes.WCHAR * 128),
                ("dwState", wintypes.DWORD),
                ("dwStateMask", wintypes.DWORD),
                ("szInfo", wintypes.WCHAR * 256),
                ("uTimeoutOrVersion", wintypes.UINT),
                ("szInfoTitle", wintypes.WCHAR * 64),
                ("dwInfoFlags", wintypes.DWORD),
                ("guidItem", ctypes.c_byte * 16),
                ("hBalloonIcon", wintypes.HICON),
            ]

        user32 = ctypes.windll.user32
        shell32 = ctypes.windll.shell32
        hwnd = user32.CreateWindowExW(0, "Static", "CodexResetCreditNotice", 0, 0, 0, 0, 0, -3, 0, 0, None)
        if not hwnd:
            return False
        data = NOTIFYICONDATAW()
        data.cbSize = ctypes.sizeof(data)
        data.hWnd = hwnd
        data.uID = 1
        data.uFlags = 0x10  # NIF_INFO
        data.szInfo = message[:255]
        data.szInfoTitle = title[:63]
        data.dwInfoFlags = {"info": 1, "warning": 2, "error": 3}.get(level, 1)
        data.uTimeoutOrVersion = 8_000
        added = bool(shell32.Shell_NotifyIconW(0, ctypes.byref(data)))
        if added:
            # Shell balloons are asynchronous. Keep the owner window and its
            # message pump alive long enough for Windows to display the banner
            # before deleting the temporary notification-area icon.
            end = time.monotonic() + 8.0
            message_record = wintypes.MSG()
            while time.monotonic() < end:
                while user32.PeekMessageW(ctypes.byref(message_record), hwnd, 0, 0, 1):
                    user32.TranslateMessage(ctypes.byref(message_record))
                    user32.DispatchMessageW(ctypes.byref(message_record))
                time.sleep(0.05)
        return added
    except Exception:
        return False
    finally:
        if added and data is not None:
            with contextlib.suppress(Exception):
                ctypes.windll.shell32.Shell_NotifyIconW(2, ctypes.byref(data))
        if hwnd:
            with contextlib.suppress(Exception):
                ctypes.windll.user32.DestroyWindow(hwnd)


class NativeTrayIcon:
    """Persistent Windows notification-area icon backed only by Win32 APIs."""

    COMMAND_OPEN = 1101
    COMMAND_CHECK = 1102
    COMMAND_TOGGLE = 1103
    COMMAND_EXIT = 1104

    def __init__(
        self,
        *,
        on_open: Callable[[], None],
        on_check: Callable[[], None],
        on_toggle: Callable[[], None],
        on_exit: Callable[[], None],
        is_enabled: Callable[[], bool],
    ) -> None:
        self.on_open = on_open
        self.on_check = on_check
        self.on_toggle = on_toggle
        self.on_exit = on_exit
        self.is_enabled = is_enabled
        self._ready = threading.Event()
        self._stop_requested = threading.Event()
        self._icon_available = threading.Event()
        self._thread: threading.Thread | None = None
        self._start_error: Exception | None = None
        self._hwnd: int | None = None

    @property
    def running(self) -> bool:
        return (
            self._thread is not None
            and self._thread.is_alive()
            and self._ready.is_set()
            and self._start_error is None
            and bool(self._hwnd)
            and self._icon_available.is_set()
        )

    @property
    def toggle_menu_text(self) -> str:
        try:
            enabled = bool(self.is_enabled())
        except Exception:
            enabled = False
        return "Pause Automatic Use" if enabled else "Start Automatic Use"

    def start(self, *, timeout: float = 5.0) -> bool:
        if os.name != "nt":
            return False
        if self._thread is not None:
            return self.running
        self._thread = threading.Thread(
            target=self._thread_main,
            name="CodexResetCreditTray",
            daemon=True,
        )
        self._thread.start()
        if not self._ready.wait(timeout):
            self.stop(timeout=timeout)
            return False
        return self.running

    def stop(self, *, timeout: float = 5.0) -> None:
        self._stop_requested.set()
        if self._hwnd:
            with contextlib.suppress(Exception):
                self._post_close(self._hwnd)
        if self._thread is not None and self._thread is not threading.current_thread():
            self._thread.join(timeout)

    def _post_close(self, hwnd: int) -> None:
        ctypes.windll.user32.PostMessageW(hwnd, 0x0010, 0, 0)  # WM_CLOSE

    def _thread_main(self) -> None:
        try:
            self._run_windows()
        except Exception as error:
            self._start_error = error
        finally:
            self._icon_available.clear()
            self._hwnd = None
            self._ready.set()

    def _replace_icon(self, register: Callable[[], bool]) -> bool:
        """Atomically reflect whether Explorer accepted the current tray icon."""
        self._icon_available.clear()
        try:
            installed = bool(register())
        except Exception:
            installed = False
        if installed:
            self._icon_available.set()
        return installed

    @staticmethod
    def _register_notify_icon(shell32: Any, data: Any) -> bool:
        """Add an icon only when Explorer also accepts version-4 semantics."""
        if not shell32.Shell_NotifyIconW(0, ctypes.byref(data)):  # NIM_ADD
            return False
        data.uTimeoutOrVersion = 4  # NOTIFYICON_VERSION_4
        if shell32.Shell_NotifyIconW(4, ctypes.byref(data)):  # NIM_SETVERSION
            return True
        # Without version 4 the callback payload has different semantics;
        # remove the partial registration instead of reporting a usable icon.
        with contextlib.suppress(Exception):
            shell32.Shell_NotifyIconW(2, ctypes.byref(data))  # NIM_DELETE
        return False

    def _dispatch_command(self, command: int) -> None:
        callback = {
            self.COMMAND_OPEN: self.on_open,
            self.COMMAND_CHECK: self.on_check,
            self.COMMAND_TOGGLE: self.on_toggle,
            self.COMMAND_EXIT: self.on_exit,
        }.get(command)
        if callback is not None:
            with contextlib.suppress(Exception):
                callback()

    def _run_windows(self) -> None:
        from ctypes import wintypes

        if not hasattr(ctypes, "WINFUNCTYPE"):
            raise OSError("Win32 callbacks are unavailable")

        WM_APP = 0x8000
        WM_CLOSE = 0x0010
        WM_DESTROY = 0x0002
        WM_LBUTTONDBLCLK = 0x0203
        WM_RBUTTONUP = 0x0205
        WM_CONTEXTMENU = 0x007B
        WM_NULL = 0x0000
        TRAY_CALLBACK = WM_APP + 41
        NIM_DELETE = 2
        NIF_MESSAGE = 0x01
        NIF_ICON = 0x02
        NIF_TIP = 0x04
        MF_STRING = 0x00
        MF_SEPARATOR = 0x800
        TPM_RIGHTBUTTON = 0x0002
        TPM_RETURNCMD = 0x0100
        TPM_NONOTIFY = 0x0080

        WNDPROC = ctypes.WINFUNCTYPE(
            ctypes.c_ssize_t,
            wintypes.HWND,
            wintypes.UINT,
            wintypes.WPARAM,
            wintypes.LPARAM,
        )

        class WNDCLASSW(ctypes.Structure):
            _fields_ = [
                ("style", wintypes.UINT),
                ("lpfnWndProc", WNDPROC),
                ("cbClsExtra", ctypes.c_int),
                ("cbWndExtra", ctypes.c_int),
                ("hInstance", wintypes.HINSTANCE),
                ("hIcon", wintypes.HICON),
                ("hCursor", wintypes.HANDLE),
                ("hbrBackground", wintypes.HBRUSH),
                ("lpszMenuName", wintypes.LPCWSTR),
                ("lpszClassName", wintypes.LPCWSTR),
            ]

        class NOTIFYICONDATAW(ctypes.Structure):
            _fields_ = [
                ("cbSize", wintypes.DWORD),
                ("hWnd", wintypes.HWND),
                ("uID", wintypes.UINT),
                ("uFlags", wintypes.UINT),
                ("uCallbackMessage", wintypes.UINT),
                ("hIcon", wintypes.HICON),
                ("szTip", wintypes.WCHAR * 128),
                ("dwState", wintypes.DWORD),
                ("dwStateMask", wintypes.DWORD),
                ("szInfo", wintypes.WCHAR * 256),
                ("uTimeoutOrVersion", wintypes.UINT),
                ("szInfoTitle", wintypes.WCHAR * 64),
                ("dwInfoFlags", wintypes.DWORD),
                ("guidItem", ctypes.c_byte * 16),
                ("hBalloonIcon", wintypes.HICON),
            ]

        user32 = ctypes.windll.user32
        shell32 = ctypes.windll.shell32
        kernel32 = ctypes.windll.kernel32
        kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
        user32.CreateWindowExW.restype = wintypes.HWND
        user32.CreateWindowExW.argtypes = [
            wintypes.DWORD,
            wintypes.LPCWSTR,
            wintypes.LPCWSTR,
            wintypes.DWORD,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            wintypes.HWND,
            wintypes.HMENU,
            wintypes.HINSTANCE,
            wintypes.LPVOID,
        ]
        user32.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
        user32.RegisterClassW.restype = wintypes.WORD
        user32.UnregisterClassW.argtypes = [wintypes.LPCWSTR, wintypes.HINSTANCE]
        user32.UnregisterClassW.restype = wintypes.BOOL
        user32.LoadIconW.restype = wintypes.HICON
        user32.LoadIconW.argtypes = [wintypes.HINSTANCE, ctypes.c_void_p]
        user32.CreatePopupMenu.restype = wintypes.HMENU
        user32.AppendMenuW.argtypes = [
            wintypes.HMENU,
            wintypes.UINT,
            ctypes.c_size_t,
            wintypes.LPCWSTR,
        ]
        user32.TrackPopupMenu.argtypes = [
            wintypes.HMENU,
            wintypes.UINT,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            wintypes.HWND,
            wintypes.LPCVOID,
        ]
        user32.TrackPopupMenu.restype = wintypes.UINT
        user32.DestroyMenu.argtypes = [wintypes.HMENU]
        user32.DestroyMenu.restype = wintypes.BOOL
        user32.DestroyWindow.argtypes = [wintypes.HWND]
        user32.DestroyWindow.restype = wintypes.BOOL
        user32.IsWindow.argtypes = [wintypes.HWND]
        user32.IsWindow.restype = wintypes.BOOL
        user32.SetForegroundWindow.argtypes = [wintypes.HWND]
        user32.SetForegroundWindow.restype = wintypes.BOOL
        user32.PostMessageW.argtypes = [
            wintypes.HWND,
            wintypes.UINT,
            wintypes.WPARAM,
            wintypes.LPARAM,
        ]
        user32.PostMessageW.restype = wintypes.BOOL
        user32.DefWindowProcW.argtypes = [
            wintypes.HWND,
            wintypes.UINT,
            wintypes.WPARAM,
            wintypes.LPARAM,
        ]
        user32.DefWindowProcW.restype = ctypes.c_ssize_t
        kernel32.GetModuleHandleW.restype = wintypes.HMODULE

        instance = kernel32.GetModuleHandleW(None)
        class_name = f"CodexResetCreditTray-{os.getpid()}-{uuid.uuid4().hex}"
        icon_data: NOTIFYICONDATAW | None = None
        icon_added = False
        class_registered = False
        taskbar_created = user32.RegisterWindowMessageW("TaskbarCreated")

        def add_icon(hwnd: int) -> bool:
            nonlocal icon_data, icon_added
            icon_added = False
            icon_data = None
            data = NOTIFYICONDATAW()
            data.cbSize = ctypes.sizeof(data)
            data.hWnd = hwnd
            data.uID = 1
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP
            data.uCallbackMessage = TRAY_CALLBACK
            data.hIcon = user32.LoadIconW(None, ctypes.c_void_p(32512))  # IDI_APPLICATION
            data.szTip = "Codex Usage Limit Reset Manager"
            if not self._register_notify_icon(shell32, data):
                return False
            icon_data = data
            icon_added = True
            return True

        def show_menu(hwnd: int) -> None:
            menu = user32.CreatePopupMenu()
            if not menu:
                return
            try:
                user32.AppendMenuW(menu, MF_STRING, self.COMMAND_OPEN, "Open Manager")
                user32.AppendMenuW(menu, MF_STRING, self.COMMAND_CHECK, "Check Now")
                user32.AppendMenuW(menu, MF_STRING, self.COMMAND_TOGGLE, self.toggle_menu_text)
                user32.AppendMenuW(menu, MF_SEPARATOR, 0, None)
                user32.AppendMenuW(menu, MF_STRING, self.COMMAND_EXIT, "Exit UI")
                point = wintypes.POINT()
                if not user32.GetCursorPos(ctypes.byref(point)):
                    return
                user32.SetForegroundWindow(hwnd)
                command = user32.TrackPopupMenu(
                    menu,
                    TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                    point.x,
                    point.y,
                    0,
                    hwnd,
                    None,
                )
                user32.PostMessageW(hwnd, WM_NULL, 0, 0)
                if command:
                    self._dispatch_command(int(command))
            finally:
                user32.DestroyMenu(menu)

        @WNDPROC
        def window_proc(hwnd: int, message: int, wparam: int, lparam: int) -> int:
            if message == TRAY_CALLBACK:
                mouse_event = int(lparam) & 0xFFFF
                if mouse_event == WM_LBUTTONDBLCLK:
                    self._dispatch_command(self.COMMAND_OPEN)
                elif mouse_event in {WM_RBUTTONUP, WM_CONTEXTMENU}:
                    show_menu(hwnd)
                return 0
            if taskbar_created and message == taskbar_created:
                # Explorer discarded the old registration during its restart.
                # Clear availability first so X can never hide an un-restorable
                # window if re-registration fails.
                self._replace_icon(lambda: add_icon(hwnd))
                return 0
            if message == WM_CLOSE:
                user32.DestroyWindow(hwnd)
                return 0
            if message == WM_DESTROY:
                user32.PostQuitMessage(0)
                return 0
            return int(user32.DefWindowProcW(hwnd, message, wparam, lparam))

        window_class = WNDCLASSW()
        window_class.lpfnWndProc = window_proc
        window_class.hInstance = instance
        window_class.lpszClassName = class_name
        hwnd = None
        try:
            if not user32.RegisterClassW(ctypes.byref(window_class)):
                raise ctypes.WinError()
            class_registered = True
            hwnd = user32.CreateWindowExW(
                0,
                class_name,
                "Codex Usage Limit Reset Manager Tray",
                0,
                0,
                0,
                0,
                0,
                None,
                None,
                instance,
                None,
            )
            if not hwnd:
                raise ctypes.WinError()
            self._hwnd = int(hwnd)
            if not self._replace_icon(lambda: add_icon(self._hwnd)):
                raise ctypes.WinError()
            self._ready.set()
            if self._stop_requested.is_set():
                user32.PostMessageW(hwnd, WM_CLOSE, 0, 0)
            message_record = wintypes.MSG()
            while True:
                result = user32.GetMessageW(ctypes.byref(message_record), None, 0, 0)
                if result == 0:
                    break
                if result == -1:
                    raise ctypes.WinError()
                user32.TranslateMessage(ctypes.byref(message_record))
                user32.DispatchMessageW(ctypes.byref(message_record))
        finally:
            self._icon_available.clear()
            if icon_added and icon_data is not None:
                with contextlib.suppress(Exception):
                    shell32.Shell_NotifyIconW(NIM_DELETE, ctypes.byref(icon_data))
            if hwnd and user32.IsWindow(hwnd):
                with contextlib.suppress(Exception):
                    user32.DestroyWindow(hwnd)
            if class_registered:
                with contextlib.suppress(Exception):
                    user32.UnregisterClassW(class_name, instance)


class Controller:
    def __init__(
        self,
        root: Path,
        *,
        services: Services | None = None,
        now: Callable[[], float] = time.time,
    ) -> None:
        self.root = root.resolve()
        self.state_dir = self.root / "state"
        self.manifest_dir = self.root / "manifests"
        self.policy_path = self.state_dir / "policy.json"
        self.notification_path = self.state_dir / "notifications.json"
        self.controller_lock_path = self.state_dir / "controller.lock"
        self.dispatch_lock_path = self.state_dir / "dispatch.lock"
        self.log_path = self.root / "logs" / "manager.jsonl"
        self.services = services or (
            LinuxServices(self.root) if sys.platform.startswith("linux") else RealServices(self.root)
        )
        self.now = now
        self.enrollment = self.state_dir / "enrollment.json"

    def _verified_now(self) -> float:
        clock = getattr(self.services, "clock", None)
        if clock is None or sys.platform != "win32" or self.now is not time.time:
            return self.now()
        try:
            return clock.now()
        except Exception as error:
            raise ManagerError("TIME_NOT_SYNCHRONIZED") from error

    def _controller_lock(self) -> FileLock:
        return FileLock(self.controller_lock_path, busy_code="CONTROLLER_BUSY")

    def _dispatch_lock(self) -> FileLock:
        return FileLock(self.dispatch_lock_path, busy_code="LIVE_DISPATCH_ACTIVE")

    def _runtime_hint(self, name: str, suffix: str) -> str | None:
        value = os.environ.get(name)
        if not value:
            return None
        path = Path(value).expanduser().resolve()
        if not path.is_file() or _platform_identity(path.suffix) != _platform_identity(suffix):
            raise ManagerError("RUNTIME_HINT_INVALID")
        return str(path)

    def _discover_installer(self) -> str | None:
        suffix = ".py" if sys.platform.startswith("linux") else ".ps1"
        explicit = self._runtime_hint("CODEX_RESET_MANAGER_RUNTIME_INSTALLER", suffix)
        if explicit:
            return explicit
        pattern = "*install_linux-*.py" if sys.platform.startswith("linux") else "install-*.ps1"
        candidates = sorted((self.root / "installers").glob(pattern))
        if len(candidates) == 1:
            return str(candidates[0].resolve())
        adjacent_name = "install_linux.py" if sys.platform.startswith("linux") else "install.ps1"
        adjacent = Path(__file__).with_name(adjacent_name)
        return str(adjacent.resolve()) if adjacent.is_file() else None

    def _load_policy(self) -> dict[str, Any]:
        if self.policy_path.exists():
            policy = _read_object(self.policy_path, "POLICY_INVALID")
            _validate_policy(policy)
        else:
            policy = _default_policy(self.now())
        installer_suffix = ".py" if sys.platform.startswith("linux") else ".ps1"
        installer = self._runtime_hint(
            "CODEX_RESET_MANAGER_RUNTIME_INSTALLER", installer_suffix
        )
        guard = self._runtime_hint("CODEX_RESET_MANAGER_RUNTIME_GUARD", ".py")
        if installer:
            policy["runtimeInstaller"] = installer
        elif not policy["runtimeInstaller"]:
            policy["runtimeInstaller"] = self._discover_installer()
        if guard:
            policy["runtimeGuard"] = guard
        _validate_policy(policy)
        return policy

    def _save_policy(self, policy: dict[str, Any]) -> None:
        policy["updatedAtUtc"] = _utc_text(self.now())
        _validate_policy(policy)
        _atomic_json(self.policy_path, policy)

    def _jobs(self) -> list[Job]:
        # Path.glob can turn a failed enumeration into an empty inventory.
        # Keep a missing first-run directory separate from a lost snapshot.
        try:
            try:
                self.manifest_dir.lstat()
            except FileNotFoundError:
                return []
            names = os.listdir(self.manifest_dir)
        except OSError as error:
            raise ManagerError("MANIFESTS_UNREADABLE") from error
        names.sort(key=os.path.normcase)
        return [_read_job(self.manifest_dir / name) for name in names if os.path.normcase(name).endswith(".json")]

    @staticmethod
    def _current_ref(job: Job) -> dict[str, str]:
        return {"jobId": job.job_id, "manifestPath": str(job.path)}

    @staticmethod
    def _ref_job(policy: Mapping[str, Any], jobs: Sequence[Job]) -> Job | None:
        reference = policy.get("currentJob")
        if not isinstance(reference, Mapping):
            return None
        matches = [job for job in jobs if job.job_id == reference.get("jobId")]
        if len(matches) != 1:
            raise ManagerError("CURRENT_JOB_MISSING")
        if _platform_identity(str(matches[0].path)) != _platform_identity(
            str(Path(reference["manifestPath"]).resolve())
        ):
            raise ManagerError("CURRENT_JOB_MISMATCH")
        return matches[0]

    def _adopt(self, policy: dict[str, Any], jobs: Sequence[Job]) -> Job | None:
        active = [job for job in jobs if not job.terminal]
        if len(active) > 1:
            raise ManagerError("MULTIPLE_ACTIVE_JOBS")
        referenced: Job | None = None
        if policy["currentJob"] is not None:
            referenced = self._ref_job(policy, jobs)
            if ("retiredPythonSha256" in policy["currentJob"]
                    and (not isinstance(self.services, LinuxServices) or referenced is None
                         or not referenced.failed_before_dispatch)):
                raise ManagerError("TASK_CONTRACT_INVALID")
            if (isinstance(self.services, LinuxServices) and referenced is not None
                    and (referenced.failed_before_dispatch or referenced.state == "SUCCEEDED"
                         or referenced.failure_code == REMOVED_BEFORE_DISPATCH)):
                # A legacy active manifest must not replace an unreconciled result.
                if active:
                    raise ManagerError("MULTIPLE_ACTIVE_JOBS")
                if referenced.account_sha256 != policy["accountEmailSha256"]:
                    raise ManagerError("ACCOUNT_CHANGED")
        if active:
            candidate = active[0]
            if (candidate.schema_version == 3 or candidate.path.name.startswith("managed-")) and (
                referenced is None or referenced.job_id != candidate.job_id
            ):
                raise ManagerError("UNCOMMITTED_JOB")
            if referenced is not None and referenced.job_id != candidate.job_id and not referenced.terminal:
                raise ManagerError("MULTIPLE_ACTIVE_JOBS")
            policy["currentJob"] = self._current_ref(candidate)
            if policy["accountEmailSha256"] is None:
                policy["accountEmailSha256"] = candidate.account_sha256
            elif policy["accountEmailSha256"] != candidate.account_sha256:
                raise ManagerError("ACCOUNT_CHANGED")
            if policy["approvedCli"] is None:
                policy["approvedCli"] = {
                    "codexExe": candidate.codex_exe,
                    "codexVersion": candidate.codex_version,
                    "codexSha256": candidate.codex_sha256,
                    "signerSubject": candidate.signer_subject,
                    "approvedAtUtc": _utc_text(self.now()),
                }
            return candidate
        return referenced

    def _validate_task_inventory(
        self, jobs: Sequence[Job], *, repair: bool = True, retired: Job | None = None
    ) -> None:
        """Require a one-to-one match between enabled consume tasks and live jobs.

        Do not revoke a different installation's tasks. After checking for
        foreign services, repair may disable orphaned local timers. Disabled
        local tasks are retained as audit records.
        """
        tasks = list(self.services.consume_tasks())
        if isinstance(self.services, LinuxServices):
            self.services.check_other_reservations(self.root, tasks)
        enabled = [task for task in tasks if task.enabled]
        enabled_names = [_platform_identity(task.name) for task in enabled]
        expected_jobs = [job for job in jobs if not job.terminal and job.task_name]
        expected_names = [_platform_identity(str(job.task_name)) for job in expected_jobs]
        valid = (
            len(enabled_names) == len(set(enabled_names))
            and len(expected_names) == len(set(expected_names))
            and sorted(enabled_names) == sorted(expected_names)
        )
        if valid:
            if retired and sum(task.name == retired.task_name for task in tasks) != 1:
                raise ManagerError("TASK_INVENTORY_MISMATCH")
            return
        if repair:
            for task in enabled:
                self.services.disable_task(task.name)
        raise ManagerError("TASK_INVENTORY_MISMATCH")

    @staticmethod
    def _credits(
        snapshot: Mapping[str, Any], protected: set[str] | None = None, *,
        released: set[str] | None = None,
    ) -> list[Credit]:
        rows = snapshot.get("credits")
        available_count = snapshot.get("availableCount")
        if not isinstance(rows, list) or type(available_count) is not int or available_count != len(rows):
            raise ManagerError("INVENTORY_INCOMPLETE")
        credits: list[Credit] = []
        hashes: set[str] = set()
        for row in rows:
            if not isinstance(row, Mapping):
                raise ManagerError("INVENTORY_INCOMPLETE")
            digest = row.get("creditIdSha256")
            expires = row.get("expiresAt")
            granted = row.get("grantedAt")
            reset_type = row.get("resetType")
            status = row.get("status")
            if (
                not isinstance(digest, str)
                or not re.fullmatch(r"[0-9a-f]{64}", digest)
                or digest in hashes
                or "expiresAt" not in row
                or (expires is not None and (type(expires) is not int or expires <= 0))
                or type(granted) is not int
                or reset_type != "codexRateLimits"
                or status != "available"
            ):
                raise ManagerError("INVENTORY_INCOMPLETE")
            hashes.add(digest)
            if expires is None:
                if protected and digest in protected and not (released and digest in released):
                    raise ManagerError("TARGET_METADATA_CHANGED")
                continue
            credits.append(Credit(digest, expires, granted, reset_type, status))
        # Reappearance takes precedence over a tie or null expiry on the
        # returned ID. Never select a candidate from a conflicted inventory.
        if released and not released.isdisjoint(hashes):
            raise _ReappearedCredit(credits)
        if credits:
            earliest = min(item.expires_at for item in credits)
            if sum(item.expires_at == earliest for item in credits) != 1:
                raise ManagerError("EARLIEST_EXPIRY_TIED")
        return sorted(credits, key=lambda item: item.expires_at)

    def _validate_runtime(
        self, policy: dict[str, Any], *, current: Job | None = None,
    ) -> tuple[Mapping[str, Any], list[Credit]]:
        if getattr(self.services, "supports_approved_cli_cache", False):
            snapshot = self.services.validate_cli(
                policy["accountEmailSha256"], policy.get("approvedCli")
            )
        else:
            snapshot = self.services.validate_cli(policy["accountEmailSha256"])
        account_hash = snapshot.get("accountEmailSha256")
        if not isinstance(account_hash, str) or not re.fullmatch(r"[0-9a-f]{64}", account_hash):
            raise ManagerError("ACCOUNT_RESPONSE_INVALID")
        if (
            policy["accountEmailSha256"] is not None
            and policy["accountEmailSha256"] != account_hash
        ):
            raise ManagerError("ACCOUNT_CHANGED")
        binary = snapshot.get("binary")
        if not isinstance(binary, Mapping):
            raise ManagerError("CLI_VALIDATION_FAILED")
        try:
            approved_at_utc = _utc_text(self.now())
            previous_approval = policy.get("approvedCli")
            if isinstance(previous_approval, Mapping):
                same_binary = (
                    _platform_identity(
                        str(Path(str(previous_approval["codexExe"])).resolve())
                    )
                    == _platform_identity(str(Path(str(binary["path"])).resolve()))
                    and str(previous_approval["codexVersion"])
                    == str(binary["version"])
                    and str(previous_approval["codexSha256"]).lower()
                    == str(binary["sha256"]).lower()
                    and str(previous_approval["signerSubject"])
                    == str(binary["signerSubject"])
                )
                if same_binary and getattr(
                    self.services, "supports_approved_cli_cache", False
                ):
                    approved_at_utc = str(previous_approval["approvedAtUtc"])
            approved = {
                "codexExe": str(Path(str(binary["path"])).resolve()),
                "codexVersion": str(binary["version"]),
                "codexSha256": str(binary["sha256"]).lower(),
                "signerSubject": str(binary["signerSubject"]),
                "approvedAtUtc": approved_at_utc,
            }
        except KeyError as error:
            raise ManagerError("CLI_VALIDATION_FAILED") from error
        if not re.fullmatch(r"[0-9a-f]{64}", approved["codexSha256"]):
            raise ManagerError("CLI_VALIDATION_FAILED")
        protected = {entry["creditIdSha256"] for entry in policy["quarantine"]}
        if policy["currentJob"]:
            protected.add(_read_job(Path(policy["currentJob"]["manifestPath"])).credit_sha256)
        released = None
        if (isinstance(self.services, LinuxServices) and current and current.armed
                and current.pre_dispatch and current.state == "ARMED"):
            released = {
                entry["creditIdSha256"] for entry in policy["quarantine"]
                if (entry["absentObservedAtUtc"] is not None or entry["reason"] == "SUCCEEDED")
                and entry["creditIdSha256"] != current.credit_sha256
            }
        try:
            credits = self._credits(snapshot, protected, released=released)
        except _ReappearedCredit as error:
            self._reject_reappearance(policy, current, error.credits, approved)
        # Commit the newly observed identity/pin only after the entire
        # read-only response has passed strict inventory validation.
        if policy["accountEmailSha256"] is None:
            policy["accountEmailSha256"] = account_hash
        policy["approvedCli"] = approved
        return snapshot, credits

    def _block(self, policy: dict[str, Any], code: str) -> None:
        current = policy.get("blocked")
        if not isinstance(current, Mapping) or current.get("code") != code:
            policy["blocked"] = {"code": code, "atUtc": _utc_text(self.now())}
            self._notify_once(
                f"block:{code}",
                "Codex Usage Limit Reset Needs Attention",
                "Automatic scheduling was stopped because a safety check needs attention.",
                "warning",
            )
        self._log("blocked", code=code)

    def _clear_block(self, policy: dict[str, Any]) -> None:
        policy["blocked"] = None

    def _notify_once(self, key: str, title: str, message: str, level: str = "info") -> None:
        record: dict[str, Any] = {}
        if self.notification_path.is_file():
            with contextlib.suppress(Exception):
                record = json.loads(self.notification_path.read_text(encoding="utf-8"))
        if record.get("lastKey") == key:
            return
        delivered = bool(self.services.notify(title, message, level))
        _atomic_json(
            self.notification_path,
            {
                "schemaVersion": 1,
                "lastKey": key,
                "atUtc": _utc_text(self.now()),
                "delivered": delivered,
            },
        )

    def _log(self, event: str, **fields: Any) -> None:
        allowed = {key: value for key, value in fields.items() if key in {"code", "state", "expiresAtUtc"}}
        now = int(self.now())
        payload = {"atUtc": _utc_text(now), "event": event, **allowed}
        rendered = json.dumps(payload, ensure_ascii=False, sort_keys=True)
        if isinstance(self.services, LinuxServices):
            # A plain append would bypass both writers' shared cap if the
            # pinned guard is unavailable. Logging must never block a pause.
            self.services.maintain_logs(self.log_path, now, rendered)
            return
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        with self.log_path.open("a", encoding="utf-8", newline="\n") as stream:
            stream.write(rendered + "\n")

    @staticmethod
    def _credit_matches_job(credit: Credit, job: Job) -> bool:
        return (
            credit.credit_sha256 == job.credit_sha256
            and credit.expires_at == job.expires_at
            and credit.granted_at == job.granted_at
            and credit.reset_type == job.reset_type
        )

    def _quarantine_credit(self, policy: dict[str, Any], credit: Credit | Job, reason: str) -> None:
        if re.fullmatch(r"[A-Z][A-Z0-9_]{2,63}", reason) is None:
            raise ManagerError("QUARANTINE_REASON_INVALID")
        digest = credit.credit_sha256
        matches = [item for item in policy["quarantine"] if item["creditIdSha256"] == digest]
        if matches:
            entry = matches[0]
            if (
                entry["expiresAt"] != credit.expires_at
                or entry["grantedAt"] != credit.granted_at
                or entry["resetType"] != credit.reset_type
            ):
                raise ManagerError("QUARANTINED_CREDIT_METADATA_CHANGED")
            return
        policy["quarantine"].append(
            {
                "creditIdSha256": digest,
                "expiresAt": credit.expires_at,
                "grantedAt": credit.granted_at,
                "resetType": credit.reset_type,
                "reason": reason,
                "firstSeenAtUtc": _utc_text(self.now()),
                "absentObservedAtUtc": (
                    _utc_text(self.now()) if reason in {REMOVED_BEFORE_DISPATCH, "SUCCEEDED"} else None
                ),
            }
        )

    @staticmethod
    def _valid_skipped_target(entry: Mapping[str, Any]) -> bool:
        granted, expires = entry["grantedAt"], entry["expiresAt"]
        if (type(granted) is not int or type(expires) is not int
                or not 0 < granted < expires < 253402300800 or entry["resetType"] != "codexRateLimits"):
            return False
        try:
            _utc_epoch(entry["firstSeenAtUtc"])
            if entry["absentObservedAtUtc"] is not None:
                _utc_epoch(entry["absentObservedAtUtc"])
        except ManagerError:
            return False
        return True

    @staticmethod
    def _unconfirmed_request(policy: Mapping[str, Any], at: float) -> bool:
        last = policy.get("lastResult")
        if not last or last["state"] != "INDETERMINATE":
            return False
        try:
            return _utc_epoch(last["expiresAtUtc"]) > at
        except ManagerError:
            return True

    def _release_unenrolled(
        self, policy: dict[str, Any], jobs: Sequence[Job], credits: Sequence[Credit]
    ) -> None:
        """A skipped candidate can stop holding up a different credit after a verified absence."""
        if (not isinstance(self.services, LinuxServices) or policy["currentJob"] is not None
                or not any(e["reason"] in NEW_CREDIT_TOO_LATE for e in policy["quarantine"])):
            return
        at = self._verified_now()
        present = {credit.credit_sha256 for credit in credits}
        enrolled, succeeded = set(), set()
        for job in jobs:
            if not job.terminal or (job.expires_at > at and job.state != "SUCCEEDED"
                                   and (job.state == "INDETERMINATE" or job.schema_version < 2
                                        or not job.pre_dispatch)):
                return
            if job.state == "SUCCEEDED" and job.account_sha256 == policy["accountEmailSha256"]:
                succeeded.add(job.credit_sha256)
            else:
                enrolled.add(job.credit_sha256)
        # No proof from an ambiguous result, even if its manifest was lost.
        if self._unconfirmed_request(policy, at):
            return
        for entry in policy["quarantine"]:
            digest = entry["creditIdSha256"]
            if (entry["reason"] in NEW_CREDIT_TOO_LATE and digest not in present
                    and digest not in enrolled and self._valid_skipped_target(entry)
                    and at < entry["expiresAt"]):
                # Keep the hash and evidence of absence so every later check
                # still rejects a reappearance, including the final write.
                # beta.12 could mistake a returning success for a late new candidate.
                entry["reason"] = "SUCCEEDED" if digest in succeeded else SKIPPED_BEFORE_ENROLLMENT
                if entry["absentObservedAtUtc"] is None:
                    entry["absentObservedAtUtc"] = _utc_text(at)

    def _reject_reappearance(
        self, policy: dict[str, Any], current: Job | None, credits: Sequence[Credit],
        approved: Mapping[str, Any],
    ) -> NoReturn:
        # Keep a verified successor. Dispatch stays blocked until a complete
        # inventory confirms absence, even inside the new enrollment margin.
        code = "QUARANTINED_CREDIT_REAPPEARED"
        if (current is not None and current.state == "ARMED" and current.armed
                and current.pre_dispatch and current.account_sha256 == policy["accountEmailSha256"]
                and self._verified_now() < current.expires_at - 15
                and any(self._credit_matches_job(item, current) for item in credits)
                and all(entry["creditIdSha256"] != current.credit_sha256 for entry in policy["quarantine"])
                and not os.path.lexists(current.path.with_suffix(".json.cancel"))
                and self._pin_available(current, approved)):
            raise PreserveActiveJobError(code)
        raise ManagerError(code)

    def _quarantine_successes(
        self, policy: dict[str, Any], jobs: Sequence[Job], current: Job | None,
        snapshot: Mapping[str, Any], credits: Sequence[Credit],
    ) -> None:
        """Include successes already released by older managers, using the same verified inventory."""
        known = {entry["creditIdSha256"] for entry in policy["quarantine"]}
        # Null-expiry rows are not candidates, but still disprove absence.
        present = {row["creditIdSha256"] for row in snapshot["credits"]}
        conflict = False
        for job in jobs:
            if job.state != "SUCCEEDED":
                continue
            if job.account_sha256 != policy["accountEmailSha256"]:
                if job is current:
                    raise ManagerError("ACCOUNT_CHANGED")
                continue
            if job.armed or job.pre_dispatch or job.failure_code is not None:
                raise ManagerError("MANIFEST_INVALID")
            if job.credit_sha256 in known:
                continue  # Never replace a stronger barrier with a success.
            if job.credit_sha256 in present and job is current:
                continue  # The current success still awaits its first absence.
            self._quarantine_credit(policy, job, "SUCCEEDED")
            if job.credit_sha256 in present:
                # An older manager detached this success without saving
                # evidence of absence. Keep its hash without inventing a date.
                policy["quarantine"][-1]["absentObservedAtUtc"] = None
                conflict = True
            known.add(job.credit_sha256)
        if conflict:
            self._reject_reappearance(policy, current, credits, policy["approvedCli"])

    def _quarantine_barrier(self, policy: dict[str, Any], credits: Sequence[Credit]) -> bool:
        by_hash = {credit.credit_sha256: credit for credit in credits}
        unresolved = False
        for entry in policy["quarantine"]:
            present = by_hash.get(entry["creditIdSha256"])
            if entry["reason"] == SKIPPED_BEFORE_ENROLLMENT and (
                entry["absentObservedAtUtc"] is None or not self._valid_skipped_target(entry)
            ):
                raise ManagerError("POLICY_INVALID")
            if present is not None:
                if entry["absentObservedAtUtc"] is not None:
                    raise ManagerError("QUARANTINED_CREDIT_REAPPEARED")
                if (
                    present.expires_at != entry["expiresAt"]
                    or present.granted_at != entry["grantedAt"]
                    or present.reset_type != entry["resetType"]
                ):
                    raise ManagerError("QUARANTINED_CREDIT_METADATA_CHANGED")
                unresolved = True
            else:
                if entry["absentObservedAtUtc"] is None:
                    entry["absentObservedAtUtc"] = _utc_text(self.now())
                if (entry["reason"] not in RELEASE_ON_ABSENCE
                        and self._verified_now() < entry["expiresAt"]):
                    unresolved = True
        return unresolved

    def _terminal_result(self, job: Job) -> dict[str, Any]:
        return {
            "state": job.state,
            "atUtc": job.terminal_at or _utc_text(self.now()),
            "expiresAtUtc": _utc_text(job.expires_at),
            "failureCode": job.failure_code,
        }

    @staticmethod
    def _removal_marker(job: Job) -> dict[str, Any] | None:
        marker = job.path.with_suffix(".json.cancel")
        if marker.is_symlink():
            raise ManagerError("TASK_CONTRACT_INVALID")
        if not marker.exists():
            return None
        if not marker.is_file():
            raise ManagerError("TASK_CONTRACT_INVALID")
        value = _read_object(marker, "TASK_CONTRACT_INVALID", manifest=True)
        if (set(value) != {"schemaVersion", "jobId", "requestedAtUtc"}
                or type(value["schemaVersion"]) is not int or value["schemaVersion"] != 1
                or value["jobId"] != job.job_id):
            raise ManagerError("TASK_CONTRACT_INVALID")
        _utc_epoch(value["requestedAtUtc"])
        return value

    def _terminal_reconciled(
        self,
        policy: dict[str, Any],
        job: Job,
        credits: Sequence[Credit],
        *,
        explicit_enable: bool = False,
    ) -> bool:
        """Return True when the terminal job's succession barrier has cleared."""
        policy["lastResult"] = self._terminal_result(job)
        current = next((credit for credit in credits if credit.credit_sha256 == job.credit_sha256), None)
        if current is not None and not self._credit_matches_job(current, job):
            raise ManagerError("TARGET_METADATA_CHANGED")
        if job.state == "SUCCEEDED":
            self._notify_once(
                f"terminal:{job.job_id}:SUCCEEDED",
                "Codex Usage Limit Reset Used",
                f"The usage limit reset expiring at {_local_time(job.expires_at)} was used safely.",
            )
            return current is None
        if job.state in {"NO_ACTION", "INDETERMINATE"} or (
            job.failure_code == "POST_DISPATCH_NO_CREDIT"
        ):
            reason = job.failure_code or job.state
            self._quarantine_credit(policy, job, job.state if reason in RELEASE_ON_ABSENCE else reason)
            level = "warning" if job.state == "NO_ACTION" else "error"
            self._notify_once(
                f"terminal:{job.job_id}:{job.state}:{job.failure_code}",
                "Codex Usage Limit Reset Result",
                "This reset will not be retried. Automation will continue after it expires.",
                level,
            )
            return self._verified_now() >= job.expires_at and current is None
        if job.state == "FAILED":
            if isinstance(self.services, LinuxServices) and job.failed_before_dispatch:
                # A fresh CLI, clock, account and complete inventory were checked
                # by this sync. Never retry this credit, even with a new job ID.
                if (current is not None or self._verified_now() < job.expires_at
                        or (job.failure_code in FAILURES_REQUIRING_ENABLE and not explicit_enable)):
                    raise ManagerError(job.failure_code)
                marker = job.path.with_suffix(".json.cancel")
                if (not job.matches_linux_timer() or job.path.parent != self.manifest_dir
                        or job.account_sha256 != policy["accountEmailSha256"]
                        or marker.exists() or marker.is_symlink()):
                    raise ManagerError("TASK_CONTRACT_INVALID")
                self.services.verify_retired(job)
                self._validate_task_inventory([job], repair=False, retired=job)
                if _read_job(job.path) != job or marker.exists() or marker.is_symlink():
                    raise ManagerError("TASK_CONTRACT_INVALID")
                self._quarantine_credit(policy, job, job.failure_code)
                return True
            if (job.pre_dispatch and job.schema_version >= 2 and not job.armed
                    and job.failure_code == REMOVED_BEFORE_DISPATCH
                    and job.account_sha256 == policy["accountEmailSha256"]):
                if isinstance(self.services, LinuxServices):
                    # Pause may publish the marker while the guard closes its
                    # read-only session, just before it records the removal.
                    marker = self._removal_marker(job)
                    if marker is not None and (not job.matches_linux_timer()
                                               or job.path.parent != self.manifest_dir):
                        raise ManagerError("TASK_CONTRACT_INVALID")
                    self.services.verify_retired(job)
                    if _read_job(job.path) != job or self._removal_marker(job) != marker:
                        raise ManagerError("TASK_CONTRACT_INVALID")
                elif job.path.with_suffix(".json.cancel").exists():
                    raise ManagerError(job.failure_code)
                self._quarantine_credit(policy, job, REMOVED_BEFORE_DISPATCH)
                return True  # The caller checks for reappearance before succession.
            if job.pre_dispatch and job.failure_code in TRANSIENT_PRE_DISPATCH_FAILURES:
                if current is None or not self._has_margin(job):
                    self._quarantine_credit(policy, job, job.failure_code)
                    return self._verified_now() >= job.expires_at and current is None
                return True
            raise ManagerError(job.failure_code or "JOB_FAILED")
        if job.state in {"DISARMED", "SUPERSEDED_CLI", "CLEANED"}:
            if (isinstance(self.services, LinuxServices) and job.state == "DISARMED"
                    and job.failure_code == "USER_CANCELLED"):
                marker = job.path.with_suffix(".json.cancel")
                if (job.schema_version != 2 or job.armed or job.path.parent != self.manifest_dir
                        or job.account_sha256 != policy["accountEmailSha256"] or marker.is_symlink()):
                    raise ManagerError("DISARM_FAILED")
                evidence = _read_object(marker, "DISARM_FAILED")
                if (set(evidence) != {"schemaVersion", "jobId", "requestedAtUtc"}
                        or type(evidence["schemaVersion"]) is not int or evidence["schemaVersion"] != 1
                        or evidence["jobId"] != job.job_id):
                    raise ManagerError("DISARM_FAILED")
                _utc_epoch(evidence["requestedAtUtc"])
                self.services.verify_retired(job)
                if not job.pre_dispatch:
                    # Older guards could record USER_CANCELLED between two writes.
                    self._quarantine_credit(policy, job, "USER_CANCELLED")
                return True
            if (isinstance(self.services, LinuxServices) and job.state == "DISARMED"
                    and job.path.name.startswith("managed-") and job.task_name):
                # A reappearance can disarm the successor while its service is
                # still exiting. Do not replace it until retirement is verified.
                if (job.armed or not job.matches_linux_timer()
                        or job.account_sha256 != policy["accountEmailSha256"]):
                    raise ManagerError("DISARM_FAILED")
                self.services.verify_retired(job)
                if not job.pre_dispatch:
                    self._quarantine_credit(policy, job, "POST_DISPATCH_PROCESS_LOST")
            elif (isinstance(self.services, LinuxServices) and any(
                entry["creditIdSha256"] == job.credit_sha256
                and entry["reason"] == REMOVED_BEFORE_DISPATCH
                for entry in policy["quarantine"]
            )):
                # Retry the post-disarm check if the previous sync was interrupted.
                self.services.verify_retired(job)
            return True
        raise ManagerError("TERMINAL_RESULT_UNKNOWN")

    def _has_margin(self, credit: Credit | Job) -> bool:
        lead = WINDOWS_START_LEAD if sys.platform == "win32" else TASK_START_LEAD_SECONDS
        return max(self.now(), self._verified_now()) <= credit.expires_at - lead - MINIMUM_SCHEDULE_MARGIN_SECONDS

    def _installer_path(self, policy: Mapping[str, Any]) -> Path:
        value = policy.get("runtimeInstaller")
        if not isinstance(value, str) or not value:
            raise ManagerError("RUNTIME_INSTALLER_NOT_FOUND")
        path = Path(value).resolve()
        suffix = ".py" if sys.platform.startswith("linux") else ".ps1"
        if not path.is_file() or _platform_identity(path.suffix) != _platform_identity(suffix):
            raise ManagerError("RUNTIME_INSTALLER_NOT_FOUND")
        return path

    def _recover_enrollment(self, policy: Mapping[str, Any]) -> None:
        """Undo only the pending attempt. A committed job survives marker cleanup."""
        if not self.enrollment.exists():
            return
        pending = _read_object(self.enrollment, "ENROLLMENT_INVALID")
        try:
            job_id = uuid.UUID(pending["jobId"])
            digest = pending["target"]["creditIdSha256"]
            if job_id.version != 4 or not re.fullmatch("[0-9a-f]{64}", digest):
                raise ValueError
        except (ValueError, TypeError, KeyError, AttributeError) as error:
            raise ManagerError("ENROLLMENT_INVALID") from error
        path = self.manifest_dir / f"managed-{job_id.hex}.json"
        committed = policy["currentJob"] == {"jobId": str(job_id), "manifestPath": str(path)}
        if not committed:
            suffix = f"{digest[:12]}-{job_id.hex[:8]}"
            name = (f"codex-reset-consume-{suffix}.timer" if isinstance(self.services, LinuxServices)
                    else rf"\CodexResetCredit\Consume-{suffix}")
            for task in self.services.consume_tasks():
                if task.enabled and _platform_identity(task.name) == _platform_identity(name):
                    self.services.disable_task(task.name)
            if path.exists():
                job = _read_job(path)
                if job.job_id != str(job_id) or job.task_name not in {None, name}:
                    raise ManagerError("CHILD_INSTALL_CLEANUP_FAILED")
                if not job.terminal:
                    self.services.disarm(job)
        self.enrollment.unlink(missing_ok=True)

    def _create_child(self, policy: dict[str, Any], credits: Sequence[Credit]) -> Job:
        if not credits:
            raise ManagerError("NO_AVAILABLE_CREDIT")
        earliest = credits[0]
        if not self._has_margin(earliest):
            self._quarantine_credit(policy, earliest, "INSUFFICIENT_LEAD_TIME")
            raise ManagerError("INSUFFICIENT_LEAD_TIME")
        approved = policy.get("approvedCli")
        if not isinstance(approved, Mapping):
            raise ManagerError("CLI_NOT_APPROVED")
        if self.enrollment.exists():
            raise ManagerError("ENROLLMENT_PENDING")
        # Both installers consume this journal under controller + dispatch locks.
        # The child must never see the previous block, account or binary pin.
        self._save_policy(policy)
        job_id = uuid.uuid4()
        expected_path = self.manifest_dir / f"managed-{job_id.hex}.json"
        _atomic_json(self.enrollment, {
            "jobId": str(job_id), "accountEmailSha256": policy["accountEmailSha256"],
            "target": {"creditIdSha256": earliest.credit_sha256, "expiresAt": earliest.expires_at,
                       "grantedAt": earliest.granted_at, "resetType": earliest.reset_type},
        })
        try:
            result = self.services.create_child(
                self._installer_path(policy),
                str(approved["codexExe"]),
                policy.get("runtimeGuard"),
            )
            jobs = self._jobs()
            active = [job for job in jobs if not job.terminal]
            if len(active) != 1:
                raise ManagerError("CHILD_JOB_NOT_UNIQUE")
            child = active[0]
            if (not self._credit_matches_job(earliest, child)
                    or child.account_sha256 != policy["accountEmailSha256"]
                    or child.job_id != str(job_id) or child.path != expected_path
                    or child.state != "ARMED" or not child.armed or not child.pre_dispatch
                    or not child.task_name or result != {**self._current_ref(child), "taskName": child.task_name}
                    or Path(child.codex_exe).resolve() != Path(approved["codexExe"]).resolve()
                    or child.codex_version != approved["codexVersion"]
                    or child.codex_sha256 != approved["codexSha256"]
                    or child.signer_subject != approved["signerSubject"]):
                raise ManagerError("CHILD_TARGET_MISMATCH")
            suffix = f"{earliest.credit_sha256[:12]}-{job_id.hex[:8]}"
            if isinstance(self.services, LinuxServices):
                if child.schema_version != 2 or child.task_name != f"codex-reset-consume-{suffix}.timer":
                    raise ManagerError("CHILD_TARGET_MISMATCH")
            elif child.schema_version != 3 or child.task_name != rf"\CodexResetCredit\Consume-{suffix}":
                raise ManagerError("CHILD_TARGET_MISMATCH")
            self._validate_task_inventory(jobs, repair=False)
            self.services.validate_task(child)
            if not self._has_margin(earliest):
                raise ManagerError("INSUFFICIENT_LEAD_TIME")
            committed = dict(policy, currentJob=self._current_ref(child))
            self._save_policy(committed)
            policy.update(committed)
        except (ManagerError, OSError) as error:
            try:
                self._recover_enrollment(policy)
            except (ManagerError, OSError) as cleanup_error:
                raise ManagerError("CHILD_INSTALL_CLEANUP_FAILED") from cleanup_error
            if isinstance(error, OSError):
                raise ManagerError("CHILD_INSTALL_FAILED") from error
            raise
        self.enrollment.unlink(missing_ok=True)
        self._notify_once(
            f"scheduled:{child.job_id}", "Codex Usage Limit Reset Scheduled",
            f"Automatic use is scheduled for {_local_time(child.process_at)}.",
        )
        self._log("scheduled", expiresAtUtc=_utc_text(child.expires_at))
        return child

    def _sync_locked(
        self, policy: dict[str, Any], jobs: Sequence[Job], *, explicit_enable: bool = False
    ) -> dict[str, Any]:
        current = self._adopt(policy, jobs)
        inventory_error: ManagerError | None = None
        try:
            self._validate_task_inventory(jobs)
        except ManagerError as error:
            if error.code not in UNANSWERED_TASK_QUERIES or current is None or current.terminal:
                raise
            # The task check below can still prove a real change from the unit files.
            inventory_error = error

        # Check the task first. Probe a separate, older pinned binary only
        # when global validation fails or the verified global pin differs.
        if current is not None and not current.terminal:
            if current.account_sha256 != policy["accountEmailSha256"]:
                raise ManagerError("ACCOUNT_CHANGED")
            try:
                self.services.validate_task(current)
            except ManagerError as error:
                if error.code in UNANSWERED_TASK_QUERIES:
                    if inventory_error and inventory_error.code == TASK_QUERY_BUS_UNAVAILABLE:
                        raise PreserveActiveJobError(inventory_error.code) from inventory_error
                    raise PreserveActiveJobError(error.code) from error
                if error.code == "TASK_TRIGGER_IN_PROGRESS":
                    if inventory_error and inventory_error.code == TASK_QUERY_BUS_UNAVAILABLE:
                        raise PreserveActiveJobError(inventory_error.code) from inventory_error
                    self._save_policy(policy)
                    return self._status_from(
                        policy,
                        current,
                        time_state="unknown",
                        reservation=None if policy.get("blocked") else "scheduled",
                    )
                if error.code != "PRE_DISPATCH_TRIGGER_ELAPSED":
                    raise
                self.services.disarm(current)
                self._quarantine_credit(
                    policy, current, "PRE_DISPATCH_TRIGGER_ELAPSED"
                )
                policy["lastResult"] = {
                    "state": "NO_ACTION",
                    "atUtc": _utc_text(self.now()),
                    "expiresAtUtc": _utc_text(current.expires_at),
                    "failureCode": "PRE_DISPATCH_TRIGGER_ELAPSED",
                }
                policy["currentJob"] = None
                self._notify_once(
                    f"terminal:{current.job_id}:NO_ACTION:PRE_DISPATCH_TRIGGER_ELAPSED",
                    "Codex Usage Limit Reset Result",
                    "The scheduled timer elapsed without a confirmed result. "
                    "Automation will continue after this reset expires.",
                    "warning",
                )
                current = None
        if inventory_error is not None:
            if current is None:
                raise inventory_error
            raise PreserveActiveJobError(inventory_error.code) from inventory_error
        if not policy["enabled"]:
            # Inventory just answered. Do not erase a real mismatch, a live
            # reference, a setup hold, or a more specific terminal failure.
            if (isinstance(self.services, LinuxServices)
                    and (policy["blocked"] or {}).get("code") in UNANSWERED_TASK_QUERIES):
                if current is None:
                    self._clear_block(policy)
                elif (current.state == "DISARMED" and not current.armed and current.pre_dispatch
                      and current.matches_linux_timer() and current.account_sha256 == policy["accountEmailSha256"]
                      and self._removal_marker(current) is not None):
                    self.services.verify_retired(current)
                    self._clear_block(policy)
            self._save_policy(policy)
            return self._status_from(policy, current, time_state="unknown")
        try:
            time_state = self.services.time_status()
            if time_state != "corrected":
                time_state = "synchronized"
            snapshot, credits = self._validate_runtime(policy, current=current)
        except ManagerError as error:
            if (current and not current.terminal and current.pre_dispatch and error.code in {
                "TIME_NOT_SYNCHRONIZED", "CLI_VALIDATION_FAILED", "CLI_PACKAGE_MISMATCH"
            } and self.services.binary_pin_available(current)):
                raise PreserveActiveJobError(error.code) from error
            raise
        if (isinstance(self.services, LinuxServices)
                and (policy["blocked"] or {}).get("code", "").startswith(REPLACEMENT_PREFIX)):
            # Re-check the actual selection snapshot, not only the recovery probe.
            self._prove_replacement(policy, current, credits)
        policy["lastSyncAtUtc"] = _utc_text(self.now())
        self._clear_block(policy)
        linux = isinstance(self.services, LinuxServices)
        # Reconcile a lost dispatch first. A reappearance would otherwise
        # disarm it via the error handler before its uncertainty was recorded.
        lost_dispatch = linux and current is not None and not current.terminal and not current.pre_dispatch
        if linux and not lost_dispatch:
            self._quarantine_successes(policy, jobs, current, snapshot, credits)
        del snapshot
        if (current and not current.terminal and current.pre_dispatch
                and self._verified_now() >= current.expires_at - 15):
            self.services.disarm(current)
            self._quarantine_credit(policy, current, "PRE_DISPATCH_TRIGGER_ELAPSED")
            policy["lastResult"] = {
                "state": "NO_ACTION", "atUtc": _utc_text(self.now()),
                "expiresAtUtc": _utc_text(current.expires_at),
                "failureCode": "PRE_DISPATCH_TRIGGER_ELAPSED",
            }
            policy["currentJob"] = None
            current = None
        if current is None:
            self._release_unenrolled(policy, jobs, credits)
        waiting = not lost_dispatch and self._quarantine_barrier(policy, credits)
        if waiting:
            self._save_policy(policy)
            return self._status_from(policy, current, time_state=time_state, reservation="waiting")

        if current is not None and current.terminal:
            if not self._terminal_reconciled(policy, current, credits, explicit_enable=explicit_enable):
                self._save_policy(policy)
                return self._status_from(policy, current, time_state=time_state, reservation="waiting")
            # Quarantine may have been added while reconciling.
            if self._quarantine_barrier(policy, credits):
                self._save_policy(policy)
                return self._status_from(policy, current, time_state=time_state, reservation="waiting")
            if linux and (current.state == "SUCCEEDED" or current.failure_code == REMOVED_BEFORE_DISPATCH):
                # Persist the result and verified absence before dropping its reference.
                self._save_policy(policy)
            policy["currentJob"] = None
            current = None

        if current is not None:
            if current.account_sha256 != policy["accountEmailSha256"]:
                raise ManagerError("ACCOUNT_CHANGED")
            if current.phase == "postDispatch":
                # A live guard owns dispatch.lock. Seeing a post-dispatch
                # nonterminal manifest after acquiring that lock means the
                # process died between retries. Never issue a new key for it.
                self._quarantine_credit(
                    policy, current, "POST_DISPATCH_PROCESS_LOST"
                )
                policy["lastResult"] = {
                    "state": "INDETERMINATE",
                    "atUtc": _utc_text(self.now()),
                    "expiresAtUtc": _utc_text(current.expires_at),
                    "failureCode": "POST_DISPATCH_UNCONFIRMED",
                }
                if linux:
                    self._save_policy(policy)
                self.services.disarm(current)
                policy["currentJob"] = None
                self._save_policy(policy)
                return self._status_from(
                    policy,
                    None,
                    time_state=time_state,
                    reservation="waiting",
                )
            earliest = credits[0] if credits else None
            target = next((item for item in credits if item.credit_sha256 == current.credit_sha256), None)
            if target is not None and not self._credit_matches_job(target, current):
                raise ManagerError("TARGET_METADATA_CHANGED")
            if target is None:
                # Legacy manifests infer the phase; only an explicit, unposted
                # reservation may release its expiry barrier early.
                removed = (
                    current.schema_version >= 2 and current.pre_dispatch
                    and current.state == "ARMED" and current.armed and current.task_name
                    and not current.path.with_suffix(".json.cancel").exists()
                )
                reason = REMOVED_BEFORE_DISPATCH if removed else "TARGET_MISSING"
                self._quarantine_credit(policy, current, reason)
                self._save_policy(policy)
                self.services.disarm(current)
                if removed:
                    retired = _read_job(current.path)
                    if (retired.job_id != current.job_id or retired.state != "DISARMED"
                            or not retired.pre_dispatch or retired.armed):
                        raise ManagerError("DISARM_FAILED")
                    self._validate_task_inventory([retired], repair=False)
                    if isinstance(self.services, LinuxServices):
                        self.services.verify_retired(retired)
                policy["lastResult"] = {
                    "state": "DISARMED" if removed else "NO_ACTION",
                    "atUtc": _utc_text(self.now()),
                    "expiresAtUtc": _utc_text(current.expires_at),
                    "failureCode": reason if removed else "PRE_DISPATCH_TARGET_MISSING",
                }
                policy["currentJob"] = None
                if self._quarantine_barrier(policy, credits):
                    self._save_policy(policy)
                    return self._status_from(
                        policy,
                        None,
                        time_state=time_state,
                        reservation="waiting",
                    )
                current = None
            elif earliest is not None and earliest.credit_sha256 != current.credit_sha256:
                # Disarming here would lose B as well as A if A disappears
                # before the next check. Keep the exact job, but block writes
                # until a complete sync proves B is again uniquely earliest.
                if (linux and current.armed and current.state == "ARMED"
                        and self._managed_before_use(current, policy)
                        and not self._has_margin(earliest) and not self._has_margin(current)
                        and self._pin_available(current, policy["approvedCli"])):
                    raise PreserveActiveJobError(EARLIER_TOO_LATE)
                if self._mark_replacement(policy, current, earliest):
                    self._finish_cancel(policy, jobs, current)
                    self._clear_block(policy)
                else:
                    self.services.disarm(current)
                policy["lastResult"] = {
                    "state": "SUPERSEDED_EARLIER",
                    "atUtc": _utc_text(self.now()),
                    "expiresAtUtc": _utc_text(current.expires_at),
                    "failureCode": None,
                }
                policy["currentJob"] = None
                current = None
                if not self._has_margin(earliest):
                    self._quarantine_credit(policy, earliest, "EARLIER_CREDIT_TOO_LATE")
                    self._save_policy(policy)
                    return self._status_from(policy, None, time_state=time_state, reservation="waiting")
            elif not self._pin_available(current, policy["approvedCli"]):
                self.services.disarm(current)
                policy["currentJob"] = None
                if not self._has_margin(current):
                    self._quarantine_credit(policy, current, "CLI_CHANGED_TOO_LATE")
                    self._save_policy(policy)
                    return self._status_from(policy, None, time_state=time_state, reservation="waiting")
                current = None
            else:
                # The exact task contract was validated before the mutable
                # global CLI probe above.
                pass

        if current is None:
            if not credits:
                self._save_policy(policy)
                return self._status_from(policy, None, time_state=time_state, reservation="none")
            if not self._has_margin(credits[0]):
                self._quarantine_credit(policy, credits[0], "INSUFFICIENT_LEAD_TIME")
                self._save_policy(policy)
                return self._status_from(
                    policy,
                    None,
                    time_state=time_state,
                    reservation="waiting",
                )
            current = self._create_child(policy, credits)
        self._save_policy(policy)
        return self._status_from(policy, current, time_state=time_state)

    def _pin_available(self, job: Job, approved: Mapping[str, Any]) -> bool:
        if (isinstance(self.services, LinuxServices)
                and job.codex_exe == approved["codexExe"]
                and job.codex_version == approved["codexVersion"]
                and job.codex_sha256 == approved["codexSha256"]
                and job.signer_subject == approved["signerSubject"]):
            return True
        return self.services.binary_pin_available(job)

    def _installation_hold(self, policy: Mapping[str, Any]) -> str | None:
        # The installer alone can compare both units with its recovery record.
        # Keep a user's pause effective even if publishing the record failed.
        if policy["enabled"] or not isinstance(self.services, LinuxServices):
            return None
        if os.path.lexists(self.state_dir / "python-replacement.json"):
            return "PYTHON_REPLACEMENT_PENDING"
        if ((policy.get("blocked") or {}).get("code") == "INSTALL_TASK_UNVERIFIED"
                or os.path.lexists(self.state_dir / "install-verification.json")):
            return "INSTALL_TASK_UNVERIFIED"
        return None

    def _managed_before_use(self, job: Job, policy: Mapping[str, Any]) -> bool:
        return (isinstance(self.services, LinuxServices) and job.schema_version == 2
                and job.pre_dispatch and job.matches_linux_timer()
                and job.path == self.manifest_dir / f"managed-{uuid.UUID(job.job_id).hex}.json"
                and policy["currentJob"] == self._current_ref(job)
                and policy["accountEmailSha256"] == job.account_sha256)

    def _retired_with_cancel(self, policy: Mapping[str, Any], job: Job | None) -> bool:
        return (job is not None and job.state == "DISARMED" and policy["enabled"]
                and self._managed_before_use(job, policy) and job.failure_code in {None, "USER_CANCELLED"}
                and os.path.lexists(job.path.with_suffix(".json.cancel")))

    @staticmethod
    def _replacement_stage(job: Job, earlier: Credit, marker: Mapping[str, Any]) -> dict[str, str]:
        # Keep policy v1 and the existing guard's three-field cancel format.
        # The digest ties an interrupted change to the same job, pin, marker
        # and earlier credit. It is private to recovery and never displayed.
        evidence = [job.job_id, str(job.path), job.task_name, job.account_sha256,
                    job.credit_sha256, job.granted_at, job.expires_at, job.reset_type,
                    job.codex_exe, job.codex_sha256, job.codex_version, job.signer_subject,
                    earlier.credit_sha256, earlier.granted_at, earlier.expires_at,
                    earlier.reset_type, marker]
        value = json.dumps(evidence, sort_keys=True, separators=(",", ":")).encode()
        tag = hashlib.sha256(value).hexdigest()[:48].upper()
        return {"code": REPLACEMENT_PREFIX + tag, "atUtc": marker["requestedAtUtc"]}

    def _mark_replacement(self, policy: dict[str, Any], job: Job, earlier: Credit) -> bool:
        # Only a newly authored marker can receive a matching stage. A record
        # is written AFTER the marker, while both writers are serialized.
        if not self._managed_before_use(job, policy) or not job.armed or job.state != "ARMED":
            return False
        with FileLock(self.state_dir / "consume.lock", busy_code="DISARM_FAILED", blocking=True):
            disk = self._load_policy()
            path = job.path.with_suffix(".json.cancel")
            if (os.path.lexists(path) or _read_job(job.path) != job
                    or not self._managed_before_use(job, disk) or not disk["enabled"]):
                raise PreserveActiveJobError("CANCELLATION_PENDING")
            if (disk["blocked"] or policy["blocked"] or self.enrollment.exists()
                    or not self._has_margin(earlier) or earlier.expires_at >= job.expires_at
                    or not self._same_pin(job, policy) or not self._same_pin(job, disk)):
                return False
            marker = {"schemaVersion": 1, "jobId": job.job_id, "requestedAtUtc": _utc_text(self.now())}
            _atomic_json(path, marker)
            if self._removal_marker(job) != marker:
                raise PreserveActiveJobError("CANCELLATION_PENDING")
            policy["blocked"] = self._replacement_stage(job, earlier, marker)
            self._save_policy(policy)
            return True

    @staticmethod
    def _same_pin(job: Job, policy: Mapping[str, Any]) -> bool:
        pin = policy.get("approvedCli") or {}
        return (pin.get("codexExe") == job.codex_exe and pin.get("codexVersion") == job.codex_version
                and pin.get("codexSha256") == job.codex_sha256 and pin.get("signerSubject") == job.signer_subject)

    def _prove_replacement(self, policy: dict[str, Any], job: Job | None, credits: Sequence[Credit]) -> None:
        if (not policy["enabled"] or job is None or not self._managed_before_use(job, policy)
                or not self._same_pin(job, policy) or self.enrollment.exists()
                or not ((job.state == "ARMED" and job.armed) or
                        (job.state == "DISARMED" and not job.armed and job.failure_code is None))
                or not credits or credits[0].expires_at >= job.expires_at
                or not any(self._credit_matches_job(c, job) for c in credits)
                or not self._has_margin(credits[0]) or self._unconfirmed_request(policy, self._verified_now())
                or self._quarantine_barrier(policy, credits)):
            raise ManagerError("CANCELLATION_PENDING")
        marker = self._removal_marker(job)
        if not marker or self._replacement_stage(job, credits[0], marker) != policy["blocked"]:
            raise ManagerError("CANCELLATION_PENDING")

    def _recover_cancellation(
        self, policy: dict[str, Any], jobs: list[Job], *, explicit: bool,
    ) -> tuple[list[Job], dict[str, Any] | None]:
        """Resolve a cancelled timer before changing consent under both locks."""
        ref = self._ref_job(policy, jobs)
        code = (policy.get("blocked") or {}).get("code", "")

        def hold(reason: str) -> tuple[list[Job], dict[str, Any]]:
            # Do not overwrite a recoverable stage on transient read failure.
            view = dict(policy, blocked={"code": reason})
            return jobs, self._status_from(view, None, time_state="unknown", reservation="attention")

        if code == "PAUSE_SAVING":
            if (policy["enabled"] or not ref or not self._managed_before_use(ref, policy)
                    or not ref.armed or ref.state != "ARMED" or self._adopt(policy, jobs) != ref):
                return hold("CANCELLATION_PENDING")
            # Already own dispatch.lock. Re-publish only if missing, leaving
            # any previously published marker byte-for-byte intact.
            self._publish_pause(policy, resuming=True)
        if not explicit and code.startswith(REPLACEMENT_PREFIX):
            try:
                if (not ref or not policy["enabled"] or not self._same_pin(ref, policy)
                        or self._adopt(policy, jobs) != ref or not self._managed_before_use(ref, policy)):
                    return hold("CANCELLATION_PENDING")
                self.services.time_status()
                probe = copy.deepcopy(policy)
                _, credits = self._validate_runtime(probe, current=ref)
                self._prove_replacement(probe, ref, credits)
                if ref.state == "ARMED":
                    jobs = self._finish_cancel(policy, jobs, ref)
                else:
                    self.services.verify_retired(ref)
                return jobs, None
            except ManagerError as error:
                return hold(error.code)
        if ref and self._cancel_pending(ref):
            if policy["enabled"] and not explicit:
                return hold(code if code and code not in RESERVATION_KEEPING_BLOCKS else "CANCELLATION_PENDING")
            jobs = self._finish_cancel(policy, jobs, ref)
        elif not explicit and self._retired_with_cancel(policy, ref):
            # A completed disarm without an attributable replacement cannot
            # establish why the previous process stopped.
            return hold(code or "CANCELLATION_PENDING")
        return jobs, None

    def _cancel_pending(self, job: Job | None) -> bool:
        return (isinstance(self.services, LinuxServices) and job is not None
                and job.schema_version == 2 and job.state == "ARMED" and job.armed
                and job.pre_dispatch and job.path.name.startswith("managed-")
                and os.path.lexists(job.path.with_suffix(".json.cancel")))

    def _finish_cancel(self, policy: dict[str, Any], jobs: Sequence[Job], job: Job) -> list[Job]:
        # Timer state can already be disabled after an interrupted disarm.
        # Require exact ownership, the old marker and a stopped service.
        try:
            if not self._managed_before_use(job, policy) or self._adopt(policy, jobs) != job:
                raise ManagerError("TASK_CONTRACT_INVALID")
            marker = self._removal_marker(job)
            if marker is None:
                raise ManagerError("DISARM_FAILED")
            tasks = list(self.services.consume_tasks())
            self.services.check_other_reservations(self.root, tasks)
            if (sum(t.name == job.task_name for t in tasks) != 1
                    or any(t.enabled and t.name != job.task_name for t in tasks)):
                raise ManagerError("TASK_INVENTORY_MISMATCH")
            if any(t.enabled for t in tasks):
                try:
                    self.services.validate_task(job)
                except ManagerError as error:
                    if error.code != "PRE_DISPATCH_TRIGGER_ELAPSED":
                        raise
            if _read_job(job.path) != job or self._removal_marker(job) != marker:
                raise ManagerError("DISARM_FAILED")
            self.services.disarm(job)
            retired = _read_job(job.path)
            if (retired != replace(job, state="DISARMED", armed=False, result="DISARMED",
                                   terminal_at=retired.terminal_at)
                    or self._removal_marker(job) != marker):
                raise ManagerError("DISARM_FAILED")
            # Disabling the timer can precede writing the terminal manifest.
            # Verify retirement only after both steps, never on an ARMED job.
            self.services.verify_retired(retired)
            refreshed = self._jobs()
            if self._ref_job(policy, refreshed) != retired or self._removal_marker(job) != marker:
                raise ManagerError("DISARM_FAILED")
            return refreshed
        except ManagerError as error:
            # Do not run generic disarm on a stale pre-recovery snapshot.
            raise PreserveActiveJobError(error.code) from error

    def _mutating_operation(
        self, operation: Callable[[dict[str, Any], list[Job]], dict[str, Any]], *, explicit: bool = False
    ) -> dict[str, Any]:
        with self._controller_lock(), self._dispatch_lock():
            policy = self._load_policy()
            if self._installation_hold(policy):
                return self._status_from(policy, self._adopt(policy, self._jobs()), time_state="unknown")
            jobs: list[Job] = []
            try:
                self._recover_enrollment(policy)
                jobs = self._jobs()
                if isinstance(self.services, LinuxServices):
                    jobs, held = self._recover_cancellation(policy, jobs, explicit=explicit)
                    if held is not None:
                        return held
                return operation(policy, jobs)
            except ManagerError as error:
                if error.code in {"CONTROLLER_BUSY", "LIVE_DISPATCH_ACTIVE"}:
                    raise
                # A failed stop or second inventory check cannot invalidate
                # a durable interruption record. Keep the original binding
                # for another complete check, without disarming stale jobs.
                stage = (policy["blocked"] or {}).get("code", "")
                if isinstance(self.services, LinuxServices) and (
                        stage.startswith(REPLACEMENT_PREFIX) or stage == "PAUSE_SAVING"):
                    view = dict(policy, blocked={"code": error.code})
                    return self._status_from(view, None, time_state="unknown", reservation="attention")
                # Any fail-closed controller decision must also prevent an
                # already-enrolled later job from running while attention is
                # required.  The one-shot audit record itself is retained.
                active = [job for job in jobs if not job.terminal]
                preserved: Job | None = None
                if (isinstance(error, PreserveActiveJobError) or error.code == "TIME_NOT_SYNCHRONIZED") and len(active) == 1:
                    preserved = active[0]
                else:
                    for active_job in active:
                        with contextlib.suppress(ManagerError):
                            self.services.disarm(active_job)
                previous = policy["blocked"]["code"] if policy["blocked"] else None
                # No answer is weaker evidence than a mismatch that was found before.
                if previous in INVENTORY_HOLDS and error.code in RESERVATION_KEEPING_BLOCKS:
                    # The guard may recheck a clock/CLI/bus failure by itself.
                    # An inventory hold requires a complete manager sync first.
                    self._log("blocked", code=error.code)
                elif (error.code not in UNANSWERED_TASK_QUERIES or previous is None
                        or (previous in RESERVATION_KEEPING_BLOCKS
                            and previous != TASK_QUERY_BUS_UNAVAILABLE)):
                    self._block(policy, error.code)
                self._save_policy(policy)
                if not active and isinstance(self.services, LinuxServices):
                    with contextlib.suppress(ManagerError):
                        referenced = self._ref_job(policy, jobs)
                        if (referenced and referenced.terminal
                                and referenced.account_sha256 == policy["accountEmailSha256"]):
                            preserved = referenced
                return self._status_from(policy, preserved, time_state=(
                    "attention" if error.code == "TIME_NOT_SYNCHRONIZED" else "unknown"
                ))

    def install_bootstrap(self) -> dict[str, Any]:
        # Installation may retain an existing attention state, but must fail
        # on broken pins, conflicting jobs or a busy controller.
        with self._controller_lock(), self._dispatch_lock():
            policy = self._load_policy()
            if self.enrollment.exists():
                raise ManagerError("ENROLLMENT_PENDING")
            current = self._adopt(policy, self._jobs())
            if (isinstance(self.services, LinuxServices) and current is not None
                    and current.failed_before_dispatch):
                # Setup still has the previous ManagerSync and wrapper here.
                # Preserve evidence only. Expiry, inventory and explicit enable
                # remain mandatory where applicable during reconciliation.
                marker = current.path.with_suffix(".json.cancel")
                if (not current.matches_linux_timer() or current.path.parent != self.manifest_dir.resolve()
                        or marker.exists() or marker.is_symlink()):
                    raise ManagerError("TASK_CONTRACT_INVALID")
                digest = self.services.verify_retired(current, installing=True)
                if digest is not None:
                    policy["currentJob"]["retiredPythonSha256"] = digest
            self._save_policy(policy)
            return self._status_from(policy, current, time_state="unknown")

    def bootstrap_status(self) -> dict[str, Any]:
        """Read a snapshot without saving, reconciling or cancelling anything."""
        policy = self._load_policy()
        try:
            current = self._adopt(policy, self._jobs())
        except ManagerError as error:
            if (error.code != "UNCOMMITTED_JOB" or not isinstance(self.services, LinuxServices)
                    or not self.enrollment.exists() or policy["currentJob"] is not None):
                raise
            # Snapshot only. Preserve durable consent and never adopt the child.
            policy["blocked"] = policy["blocked"] or {"code": "UNCOMMITTED_JOB"}
            return self._status_from(policy, None, time_state="unknown")
        try:
            state = "corrected" if self.services.time_status() == "corrected" else "synchronized"
        except ManagerError as error:
            state = "attention"
            if policy["enabled"] and not policy["blocked"]:
                policy["blocked"] = {"code": error.code}
        return self._status_from(policy, current, time_state=state)

    def enable(self) -> dict[str, Any]:
        def action(policy: dict[str, Any], jobs: list[Job]) -> dict[str, Any]:
            policy["enabled"] = True
            if (policy["blocked"] or {}).get("code") not in INVENTORY_HOLDS:
                self._clear_block(policy)
            # ManagerChildOnly validates the on-disk policy before enrolling.
            # Persist consent while controller+dispatch locks still serialize
            # the transition; a later failure is written back as blocked.
            self._save_policy(policy)
            return self._sync_locked(policy, jobs, explicit_enable=True)

        return self._mutating_operation(action, explicit=True)

    def _publish_pause(self, policy: dict[str, Any], *, resuming: bool = False) -> None:
        """Revoke consent without waiting for dispatch.lock or a server reply."""
        if not isinstance(self.services, LinuxServices):
            self._save_policy(policy)
            return
        with contextlib.ExitStack() as locks:
            # While idle, keep a newly arriving guard out until both files
            # agree. If a guard is already running, do not wait for its reply.
            idle = False
            if not resuming and policy["currentJob"]:
                try:
                    locks.enter_context(self._dispatch_lock())
                    idle = True
                except ManagerError as error:
                    if error.code != "LIVE_DISPATCH_ACTIVE":
                        raise
            locks.enter_context(FileLock(self.state_dir / "consume.lock", busy_code="DISARM_FAILED", blocking=True))
            # A guard returning from a read must see the matching marker by
            # the time it observes disabled consent. Never mark a final failure.
            try:
                ref = policy["currentJob"]
                if ref is None:
                    return
                path = Path(ref["manifestPath"]).resolve()
                if path.parent != self.manifest_dir or path.suffix != ".json":
                    raise ManagerError("CURRENT_JOB_MISMATCH")
                job = _read_job(path)
                if job.job_id != ref["jobId"]:
                    raise ManagerError("CURRENT_JOB_MISMATCH")
                marker = path.with_suffix(".json.cancel")
                if (not job.terminal or job.state == "INDETERMINATE") and not (
                    marker.exists() or marker.is_symlink()
                ):
                    if idle and job.state == "ARMED" and job.armed and self._managed_before_use(job, policy):
                        policy["blocked"] = {"code": "PAUSE_SAVING", "atUtc": _utc_text(self.now())}
                        self._save_policy(policy)
                    _atomic_json(marker, {
                        "schemaVersion": 1, "jobId": job.job_id,
                        "requestedAtUtc": _utc_text(self.now()),
                    })
                # Leave PAUSE_SAVING durable if publishing the marker failed.
                if (policy["blocked"] or {}).get("code") == "PAUSE_SAVING":
                    self._clear_block(policy)
            finally:
                self._save_policy(policy)

    @contextlib.contextmanager
    def _pause_controller_lock(self) -> Iterator[None]:
        # ManagerSync may still own controller.lock at login. Only wait for
        # initial lock contention. Never replay a partially completed pause.
        with contextlib.ExitStack() as stack:
            stop = time.monotonic() + 5.0
            while True:
                try:
                    stack.enter_context(self._controller_lock())
                    break
                except ManagerError as error:
                    remaining = stop - time.monotonic()
                    if (not isinstance(self.services, LinuxServices)
                            or error.code != "CONTROLLER_BUSY"
                            or not isinstance(error.__cause__, BlockingIOError)
                            or remaining <= 0):
                        raise
                    time.sleep(min(0.2, remaining))
            yield

    def pause(self) -> dict[str, Any]:
        with self._pause_controller_lock():
            policy = self._load_policy()
            if self._installation_hold(policy):
                return self._status_from(policy, self._adopt(policy, self._jobs()), time_state="unknown")
            policy["enabled"] = False
            self._clear_block(policy)
            self._publish_pause(policy)
            jobs = self._jobs()
            active = [job for job in jobs if not job.terminal]
            current = self._ref_job(policy, jobs) if policy["currentJob"] else None
            if len(active) > 1:
                self._block(policy, "MULTIPLE_ACTIVE_JOBS")
            cancellation_targets = {job.job_id: job for job in active}
            # During a nothingToReset retry the guard intentionally leaves a
            # crash-safe terminal INDETERMINATE sentinel while it retains the
            # raw ID in memory. Request cancellation for the referenced job
            # even though its persisted state already looks terminal.
            linux = isinstance(self.services, LinuxServices)
            finished = (linux and current is not None and current.terminal
                        and current.state != "INDETERMINATE" and not current.armed)
            if finished:
                # These final results cannot send. Keep the timer stopped without
                # fabricating a pending cancellation on an already finished job.
                if current.matches_linux_timer():
                    self.services.disable_task(current.task_name)
            elif current is not None:
                cancellation_targets[current.job_id] = current
            for job in cancellation_targets.values():
                self.services.disarm(job)
            if len(active) == 1 and not finished:
                current = active[0]
                with contextlib.suppress(ManagerError):
                    current = _read_job(active[0].path)
                policy["currentJob"] = self._current_ref(current)
            if linux and current is not None and current.terminal:
                policy["lastResult"] = self._terminal_result(current)
            elif current is not None:
                policy["lastResult"] = {
                    "state": current.state if current.terminal else "CANCEL_REQUESTED",
                    "atUtc": _utc_text(self.now()),
                    "expiresAtUtc": _utc_text(current.expires_at),
                    "failureCode": None,
                }
            if linux:
                # A previous install could have moved the wrapper while an
                # enabled timer still belongs to another root. Do not disable
                # an unverified job, or claim that all reservations stopped.
                try:
                    self._validate_task_inventory((), repair=False)
                except ManagerError as error:
                    self._block(policy, error.code)
                    self._save_policy(policy)
                    return self._status_from(policy, current, time_state="unknown")
            self._save_policy(policy)
            self._notify_once(
                "paused",
                "Codex Usage Limit Reset Manager",
                "Automatic use has been paused.",
            )
            return self._status_from(policy, current, time_state="unknown")

    def sync(self, *, scheduled: bool = False) -> dict[str, Any]:
        def action(policy: dict[str, Any], jobs: list[Job]) -> dict[str, Any]:
            return self._sync_locked(policy, jobs)

        try:
            result = self._mutating_operation(action)
        except ManagerError as error:
            if scheduled and error.code in {"CONTROLLER_BUSY", "LIVE_DISPATCH_ACTIVE"}:
                return self.bootstrap_status()
            raise
        if scheduled and isinstance(self.services, LinuxServices):
            self.services.maintain_logs(self.log_path, int(self.now()))
        return result

    def doctor(self) -> dict[str, Any]:
        issues: list[str] = []
        try:
            status = self.bootstrap_status()
            policy = self._load_policy()
            if status["blockedCode"]:
                issues.append(status["blockedCode"])
            if status["timeStatus"] == "attention":
                issues.append("TIME_NOT_SYNCHRONIZED")
            if self.enrollment.exists():
                issues.append("ENROLLMENT_PENDING")
            if isinstance(self.services, LinuxServices):
                if os.path.lexists(self.state_dir / "logs.lock"):
                    # Older pinned runtimes do not publish a maintenance result.
                    with contextlib.suppress(ManagerError):
                        inspect = getattr(self.services._guard_module(), "linux_log_issue", None)
                        if callable(inspect) and inspect(self.log_path):
                            issues.append("LOG_RECORDS_MAY_BE_MISSING")
                if policy["enabled"]:
                    issue = self.services.sync_timer_issue()
                    if issue:
                        issues.append(issue)
                if "ENROLLMENT_PENDING" in issues and status["blockedCode"] == "UNCOMMITTED_JOB":
                    return {"healthy": False, "issues": sorted(set(issues)), "status": status}
            jobs = self._jobs()
            current = self._adopt(policy, jobs)
            if not policy["enabled"] and self._cancel_pending(current) and not status["blockedCode"]:
                issues.append("CANCELLATION_CLEANUP_PENDING")
            try:
                self._validate_task_inventory(jobs, repair=False)
                if current and not current.terminal:
                    self.services.validate_task(current)
                    if not self.services.binary_pin_available(current):
                        issues.append("CLI_PIN_UNAVAILABLE")
                    if not current.armed or self._verified_now() >= current.expires_at - 15:
                        issues.append("RESERVATION_INACTIVE")
            except ManagerError as error:
                issues.append(error.code)
            try:
                _, credits = self._validate_runtime(policy)
                waiting = self._quarantine_barrier(policy, credits)
                if policy["enabled"] and credits and not waiting and not current:
                    issues.append("RESERVATION_MISSING")
            except ManagerError as error:
                issues.append(error.code)
            for key, code in (("runtimeInstaller", "RUNTIME_INSTALLER_NOT_FOUND"),
                              ("runtimeGuard", "GUARD_RUNTIME_NOT_FOUND")):
                if not policy[key] or not Path(policy[key]).is_file():
                    issues.append(code)
        except ManagerError as error:
            status = {"automation": "attention", "enabled": False,
                      "reservationStatus": "attention", "blockedCode": error.code}
            issues.append(error.code)
        return {"healthy": not issues, "issues": sorted(set(issues)), "status": status}

    def _reservation_reason(
        self, policy: Mapping[str, Any], current: Job | None, blocked_code: str | None
    ) -> str | None:
        """Explain a remaining reset that was skipped only for lack of lead time.

        Uses the last saved inventory. Any outcome that is still unresolved
        takes precedence and yields None, as does any unreadable evidence.
        """
        if (not policy["enabled"] or current is not None
                or blocked_code not in {None, INSUFFICIENT_LEAD_TIME}):
            return None
        now = self.now()
        late: set[str] = set()
        waiting_for_previous = False
        if self._unconfirmed_request(policy, now):
            return None
        for entry in policy["quarantine"]:
            expires = entry["expiresAt"]
            if type(expires) is not int:
                return None
            absent = entry["absentObservedAtUtc"] is not None
            if absent and (now >= expires or entry["reason"] in RELEASE_ON_ABSENCE):
                continue
            if entry["reason"] not in LEAD_TIME_QUARANTINE_REASONS:
                return None
            if absent:
                waiting_for_previous = True
            elif now < expires:
                late.add(entry["creditIdSha256"])
        if waiting_for_previous:
            return WAITING_FOR_PREVIOUS
        if not late:
            return None
        try:
            jobs = self._jobs()
        except ManagerError:
            return None
        for job in jobs:
            # A cancelled job may have reached dispatch first. Schema 1 only
            # infers its phase, so it cannot prove that nothing was sent.
            if job.schema_version >= 2 and job.pre_dispatch:
                continue
            if job.credit_sha256 in late or (job.state != "SUCCEEDED" and now < job.expires_at):
                return None
        return INSUFFICIENT_LEAD_TIME

    @staticmethod
    def _result_pending(job: Job) -> bool:
        # A running guard may still replace its durable crash sentinel.
        # Probe the existing lock read-only and never delay a status request.
        if job.state != "INDETERMINATE" or os.name != "posix":
            return False
        import fcntl

        lock = job.path.with_suffix(".json.lock")
        try:
            if lock.is_symlink():
                return True
            with lock.open("rb") as stream:
                fcntl.flock(stream, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except FileNotFoundError:
            return False
        except OSError:
            return True
        return False

    def _status_from(
        self,
        policy: Mapping[str, Any],
        current: Job | None,
        *,
        time_state: str,
        reservation: str | None = None,
    ) -> dict[str, Any]:
        blocked = policy.get("blocked")
        setup = self._installation_hold(policy)
        blocked_code = blocked.get("code") if isinstance(blocked, Mapping) else setup
        if isinstance(self.services, LinuxServices) and blocked_code:
            if blocked_code.startswith(REPLACEMENT_PREFIX):
                blocked_code = "REPLACEMENT_VERIFYING"
            if blocked_code in {"PAUSE_SAVING", "REPLACEMENT_VERIFYING"}:
                reservation = "attention"
        cancelling = (self._cancel_pending(current) or self._retired_with_cancel(policy, current)
                      or blocked_code in {"PAUSE_SAVING", "REPLACEMENT_VERIFYING"})
        if cancelling and policy["enabled"]:
            if not blocked_code or blocked_code in RESERVATION_KEEPING_BLOCKS:
                blocked_code = "CANCELLATION_PENDING"
            reservation = "attention"
        if blocked_code:
            automation = "attention"
        elif policy["enabled"]:
            automation = "on"
        else:
            automation = "paused"
        if reservation is None:
            if (blocked_code in UNANSWERED_TASK_QUERIES and current is not None and not current.terminal
                    and current.armed and current.pre_dispatch
                    and self.now() < current.expires_at - 15):
                reservation = "verifying"
            elif blocked_code:
                reservation = "attention"
            elif current is not None and not current.terminal:
                reservation = "scheduled" if current.armed else "preparing"
            elif current is not None:
                reservation = "waiting"
            else:
                reservation = "none"
        approved = policy.get("approvedCli")
        cli_status = "compatible" if isinstance(approved, Mapping) else "pending"
        if blocked_code and blocked_code.startswith(("CLI_", "GUARD_")):
            cli_status = "attention"
        reason = self._reservation_reason(policy, current, blocked_code)
        extra = {"setupRecovery": setup} if setup else {}
        if reason == WAITING_FOR_PREVIOUS:
            until = max(entry["expiresAt"] for entry in policy["quarantine"]
                        if entry["reason"] in LEAD_TIME_QUARANTINE_REASONS
                        and entry["absentObservedAtUtc"] is not None)
            extra["reservationReasonExpiresAtUtc"] = _utc_text(until)
            reservation = "waiting"
        last_result = policy.get("lastResult")
        show_times = current is not None and not current.terminal and not cancelling
        if isinstance(self.services, LinuxServices) and current is not None:
            pending = self._result_pending(current)
            if current.terminal:
                # A reply can arrive after Pause, or before the next sync.
                # Never present a previous success as this job's outcome.
                last_result = self._terminal_result(current)
                if pending:
                    extra["lastResultProvisional"] = True
            if not policy["enabled"]:
                show_times = False
                if not blocked_code and (not current.terminal or pending):
                    reservation = "cancelling"
            elif pending and not blocked_code:
                reservation = "pending"
        return {
            **extra,
            "automation": automation,
            "enabled": bool(policy["enabled"]),
            "nextExpiresAtUtc": _utc_text(current.expires_at) if show_times else None,
            "nextProcessAtUtc": _utc_text(current.process_at) if show_times else None,
            "cliStatus": cli_status,
            "timeStatus": time_state,
            "lastResult": last_result,
            "reservationStatus": reservation,
            "reservationReason": reason,
            "blockedCode": blocked_code,
        }


def _local_time(epoch: int) -> str:
    return datetime.fromtimestamp(epoch, UTC).astimezone().strftime("%Y-%m-%d %H:%M:%S")


def _system_time_label() -> str:
    return "System time" if sys.platform.startswith("linux") else "Windows time"


ERROR_MESSAGES = {
    "ACCOUNT_CHANGED": "The Codex account has changed.",
    "CHILD_INSTALL_FAILED": "Could not register the one-shot job.",
    "CHILD_TARGET_MISMATCH": "The selected reset changed during registration.",
    "ENROLLMENT_PENDING": "An interrupted registration needs a check.",
    "UNCOMMITTED_JOB": (
        "The reservation was not committed. Run 'codex-reset-manager pause' to stop "
        "automatic use or 'codex-reset-manager sync' to reconcile the saved setting."
    ),
    "CANCELLATION_CLEANUP_PENDING": "Automatic use is off. Cancellation is not complete yet.",
    "PAUSE_SAVING": "Automatic use is off. Pause cleanup is pending.",
    "REPLACEMENT_VERIFYING": "The earlier reservation must be verified again.",
    EARLIER_TOO_LATE: (
        "An earlier reset is too close to expiry. The existing reservation is on hold. "
        "Run 'codex-reset-manager sync' to check the list again."
    ),
    "CANCELLATION_PENDING": (
        "This job has a cancellation request. Run 'codex-reset-manager pause' to finish "
        "pausing or 'codex-reset-manager enable' to check and schedule again."
    ),
    "INSTALL_TASK_UNVERIFIED": (
        "Automatic use is paused. Restore the systemd user session and run setup again "
        "to verify the existing reservation before enabling it."
    ),
    "PYTHON_REPLACEMENT_PENDING": (
        "Automatic use is paused. Run setup again with --pause-and-replace-python "
        "to finish cancelling the original reservation."
    ),
    "INSTALL_ROLLBACK_INCOMPLETE": (
        "The reservation changed during setup. Check the reservation and its history before enabling automatic use."
    ),
    "RESERVATION_MISSING": "An expiring reset has no reservation.",
    "RESERVATION_INACTIVE": "The reservation is no longer active.",
    "MANIFESTS_UNREADABLE": (
        "Cannot read reservation history. Check access to the manifests folder, then run 'doctor' and 'sync'."
    ),
    "LOG_RECORDS_MAY_BE_MISSING": (
        "Some recent log entries may be missing. Check disk space and log folder permissions, "
        "then run 'doctor' again after the next scheduled sync."
    ),
    "SYNC_TIMER_MISSING": "The sync timer is missing. Run 'sh setup-linux.sh' again.",
    "SYNC_SERVICE_MISSING": "The sync service is missing. Run 'sh setup-linux.sh' again.",
    "SYNC_TIMER_DISABLED": "The sync timer is disabled. Run 'sh setup-linux.sh' to enable it.",
    "SYNC_TIMER_STOPPED": "The sync timer is stopped. Run 'sh setup-linux.sh' to restart it.",
    "SYNC_TIMER_ELAPSED": "No future sync is scheduled. Run 'sh setup-linux.sh' to repair the timer.",
    "SYNC_TIMER_RUNTIME_ONLY": "Sync is enabled for this session only. Run 'sh setup-linux.sh' again.",
    "SYNC_TIMER_WRONG_SERVICE": "The sync timer targets another service. Check its unit file and rerun setup.",
    "SYNC_RELOAD_NEEDED": "Sync units changed on disk. Review them before running 'systemctl --user daemon-reload'.",
    "SYNC_TIMER_FAILED": "The sync timer failed. Check 'systemctl --user status codex-reset-manager-sync.timer'.",
    "SYNC_SERVICE_FAILED": "Scheduled sync failed. Check 'systemctl --user status codex-reset-manager-sync.service'.",
    "SYNC_TIMER_UNVERIFIED": "Could not verify scheduled sync. Check the systemd user session and rerun 'doctor'.",
    "CLI_VALIDATION_FAILED": "Codex CLI compatibility could not be verified.",
    "TIME_NOT_SYNCHRONIZED": (
        "System time is not synchronized."
        if sys.platform.startswith("linux")
        else "Windows time and the two network clocks could not be verified."
    ),
    "MULTIPLE_ACTIVE_JOBS": "Multiple active jobs were found, so automation stopped safely.",
    "TASK_CONTRACT_INVALID": (
        "The scheduled job configuration has changed."
        if sys.platform.startswith("linux")
        else "The Scheduled Task configuration has changed."
    ),
    TASK_QUERY_TIMEOUT: (
        "systemd did not answer in time. Any existing reservation is kept and will be checked again."
    ),
    TASK_QUERY_BUS_UNAVAILABLE: (
        "The systemd user bus could not be reached. The reservation needs verification before use."
    ),
    FAILED_TASK_CHECK: (
        "The previous job failed a safety check. After it expires, check the units and run "
        "'codex-reset-manager enable' to verify them again."
    ),
    FAILED_ACCOUNT_CHECK: (
        "The account did not match when the previous job ran. Sign in to the original account "
        "and run 'codex-reset-manager enable' after that reset expires."
    ),
    FAILED_INVENTORY_CHECK: (
        "The previous job could not verify the reset list. After that reset expires, "
        "run 'codex-reset-manager enable' to check the list again."
    ),
    "INSUFFICIENT_LEAD_TIME": "There is not enough time left to schedule this reset safely.",
    "LIVE_DISPATCH_ACTIVE": "A usage limit reset is being used now. Try again shortly.",
    "CONTROLLER_BUSY": "Another manager check is already running.",
    "QUARANTINED_CREDIT_REAPPEARED": (
        "A previous reset reappeared. Check your usage history. "
        "Automatic use is on hold until the list is verified again."
    ),
    "TASK_INVENTORY_MISMATCH": (
        "Scheduled timers do not match this installation. Check the previous "
        "installation path and pause any remaining reservation there."
    ),
    "SYSTEMD_UNAVAILABLE": "The systemd user manager is unavailable.",
    "GUARD_RUNTIME_OUTDATED": "Update the Linux installation to verify the previous failed job.",
    "RETIRED_PYTHON_UNVERIFIED": (
        "The previous job's Python path could not be verified. Have an administrator restore "
        "the original ManagerSync unit and wrapper from a trusted backup. "
        "Run setup again, then 'codex-reset-manager enable' after expiry."
    ),
    "UI_UNAVAILABLE_ON_LINUX": "The manager UI is not available on Linux.",
}


def _human_status(status: Mapping[str, Any]) -> str:
    automation = {"on": "On", "paused": "Paused", "attention": "Needs attention"}.get(
        status.get("automation"), "Needs attention"
    )
    linux = sys.platform.startswith("linux")
    if linux and status.get("automation") == "attention":
        automation += " (still enabled)" if status.get("enabled") else " (off)"
    lines = [f"Automatic use: {automation}"]
    if linux:
        reservation = {
            "scheduled": "Scheduled",
            "cancelling": "Cancellation requested, waiting for the current job to finish",
            "pending": "Waiting for the current result",
            "preparing": "Preparing",
            "waiting": "Waiting for the next eligible reset",
            "none": "No reservation",
            "verifying": "Kept, waiting for verification",
            "attention": "Needs attention",
        }.get(status.get("reservationStatus"))
        if reservation:
            lines.append(f"Reservation: {reservation}")
        # A blocked manager already prints its own explanation below.
        if (status.get("automation") == "on"
                and status.get("reservationReason") == INSUFFICIENT_LEAD_TIME):
            lines.append("Reason: The remaining reset expires too soon to schedule automatic use safely.")
        elif (status.get("automation") == "on"
              and status.get("reservationReason") == WAITING_FOR_PREVIOUS
              and isinstance(until := status.get("reservationReasonExpiresAtUtc"), str)):
            lines.append(f"Reason: Waiting for the previous reset to expire at {_local_time(_utc_epoch(until))}.")
    expires = status.get("nextExpiresAtUtc")
    process = status.get("nextProcessAtUtc")
    if isinstance(expires, str):
        lines.append(f"Next reset expires: {_local_time(_utc_epoch(expires))}")
    if isinstance(process, str):
        scheduled = not linux or status.get("reservationStatus") == "scheduled"
        label = "Automatic use scheduled" if scheduled else "Planned use"
        lines.append(f"{label}: {_local_time(_utc_epoch(process))}")
    if linux and status.get("lastResultProvisional"):
        lines.append("The current result is pending. Check again shortly.")
    elif linux and isinstance(status.get("lastResult"), Mapping):
        last = {
            "SUCCEEDED": "Used successfully",
            "NO_ACTION": "No action taken",
            "INDETERMINATE": "Outcome unknown",
            "FAILED": "Failed",
            "DISARMED": "Cancelled",
        }.get(status["lastResult"].get("state"))
        if last:
            lines.append(f"Last result: {last}")
    cli_text = {
        "compatible": "Compatible",
        "pending": "Not checked",
        "attention": "Needs attention",
    }.get(status.get("cliStatus"), "Needs attention")
    time_text = {
        "corrected": "Corrected locally",
        "synchronized": "Synchronized",
        "unknown": "Not checked",
        "attention": "Needs attention",
    }.get(status.get("timeStatus"), "Needs attention")
    lines.append(f"Codex CLI: {cli_text}")
    lines.append(f"{_system_time_label()}: {time_text}")
    code = status.get("blockedCode")
    if linux and code == "TIME_NOT_SYNCHRONIZED" and status.get("timeStatus") == "synchronized":
        lines.append("The clock check now passes. The previous sync could not verify the time.")
    elif linux and code in {"CLI_VALIDATION_FAILED", "CLI_PACKAGE_MISMATCH"}:
        lines.append("Check the global npm installation of Codex CLI and sign in with ChatGPT.")
    elif code:
        lines.append(ERROR_MESSAGES.get(str(code), "A safety check needs attention."))
    if linux and status.get("setupRecovery") in ERROR_MESSAGES:
        if status["setupRecovery"] != status.get("blockedCode"):
            lines.append(ERROR_MESSAGES[status["setupRecovery"]])
    elif linux and status.get("automation") == "attention":
        if status.get("enabled") and code in {"CLI_VALIDATION_FAILED", "CLI_PACKAGE_MISMATCH",
                                              "TIME_NOT_SYNCHRONIZED"}:
            last = status.get("lastResult") or {}
            if not status.get("lastResultProvisional") and last.get("state") not in {"INDETERMINATE", "FAILED"}:
                lines.append("A later sync can schedule a reset if checks pass. Run 'codex-reset-manager pause' to stop.")
        lines.append("Run 'codex-reset-manager doctor' for details.")
    return "\n".join(lines)


def _console_print(value: str, *, error: bool = False) -> None:
    """Write CLI output when the selected interpreter has a console stream."""
    stream = sys.stderr if error else sys.stdout
    if stream is not None:
        print(value, file=stream)


def _publish_ui_ready(
    state_dir: Path,
    *,
    manager_path: Path | None = None,
    pid: int | None = None,
    now: Callable[[], float] = time.time,
) -> Path:
    """Publish a secret-free marker only after the tray is operational."""
    runtime = (manager_path or Path(__file__)).resolve()
    marker = state_dir / UI_READY_FILENAME
    actual_pid = os.getpid() if pid is None else pid
    if type(actual_pid) is not int or actual_pid <= 0:
        raise ManagerError("UI_READY_PID_INVALID")
    _atomic_json(
        marker,
        {
            "schemaVersion": 1,
            "pid": actual_pid,
            "readyAtUtc": _utc_text(now()),
            "managerSha256": hashlib.sha256(runtime.read_bytes()).hexdigest(),
            "trayReady": True,
        },
    )
    return marker


def run_ui(controller: Controller) -> int:
    if sys.platform.startswith("linux"):
        raise ManagerError("UI_UNAVAILABLE_ON_LINUX")
    import tkinter as tk
    from tkinter import messagebox, ttk

    lease = UiInstanceLease(controller.state_dir)
    if not lease.acquire():
        return 0

    root: Any = None
    tray: NativeTrayIcon | None = None
    try:
        root = tk.Tk()
        root.title("Codex Usage Limit Reset Manager")
        root.geometry("600x430")
        root.minsize(560, 400)
        root.configure(background="#FFFFFF")
        root.option_add("*Font", ("Segoe UI", 10))

        style = ttk.Style(root)
        style.configure("Manager.TFrame", background="#FFFFFF")
        style.configure(
            "Manager.Title.TLabel",
            background="#FFFFFF",
            foreground="#202124",
            font=("Segoe UI", 18, "bold"),
        )
        style.configure(
            "Manager.Subtitle.TLabel",
            background="#FFFFFF",
            foreground="#4B5563",
            font=("Segoe UI", 10),
        )
        style.configure(
            "Manager.Caption.TLabel",
            background="#FFFFFF",
            foreground="#667085",
            font=("Segoe UI", 10),
        )
        for tone, color in _UI_TONE_COLORS.items():
            style.configure(
                f"Manager.{tone}.Status.TLabel",
                background="#FFFFFF",
                foreground=color,
                font=(
                    "Segoe UI",
                    10,
                    "bold" if tone in {"positive", "info", "warning", "danger"} else "normal",
                ),
            )
        style.configure(
            "Manager.Footer.TLabel",
            background="#FFFFFF",
            foreground="#667085",
            font=("Segoe UI", 9),
        )
        style.configure("Manager.TButton", font=("Segoe UI", 10), padding=(12, 7))

        frame = ttk.Frame(root, padding=(32, 24, 32, 18), style="Manager.TFrame")
        frame.pack(fill="both", expand=True)
        title = ttk.Label(
            frame,
            text="Codex Usage Limit Reset Manager",
            style="Manager.Title.TLabel",
        )
        title.pack(anchor="w")
        subtitle = ttk.Label(
            frame,
            text="Safely uses one selected usage limit reset about five minutes before it expires.",
            style="Manager.Subtitle.TLabel",
            wraplength=520,
        )
        subtitle.pack(anchor="w", pady=(4, 14))

        variables = {
            name: tk.StringVar(value="Checking...")
            for name in ("automation", "expires", "process", "cli", "clock", "result", "reservation")
        }
        labels = (
            ("Automatic use", "automation"),
            ("Next reset expires", "expires"),
            ("Scheduled use", "process"),
            ("Codex CLI", "cli"),
            (_system_time_label(), "clock"),
            ("Last result", "result"),
            ("Next reservation", "reservation"),
        )
        grid = ttk.Frame(frame, style="Manager.TFrame")
        grid.pack(fill="x")
        value_labels: dict[str, Any] = {}
        for row, (caption, name) in enumerate(labels):
            ttk.Label(
                grid,
                text=caption,
                style="Manager.Caption.TLabel",
            ).grid(
                row=row,
                column=0,
                sticky="w",
                pady=3,
                padx=(0, 28),
            )
            value_label = ttk.Label(
                grid,
                textvariable=variables[name],
                style="Manager.muted.Status.TLabel",
            )
            value_label.grid(
                row=row,
                column=1,
                sticky="w",
                pady=3,
            )
            value_labels[name] = value_label
        grid.columnconfigure(0, minsize=172)
        grid.columnconfigure(1, weight=1)

        buttons = ttk.Frame(frame, style="Manager.TFrame")
        buttons.pack(fill="x", pady=(20, 0))
        toggle = ttk.Button(
            buttons,
            text="Start Automatic Use",
            style="Manager.TButton",
        )
        refresh = ttk.Button(buttons, text="Check Now", style="Manager.TButton")
        doctor_button = ttk.Button(
            buttons,
            text="Troubleshoot and Logs",
            style="Manager.TButton",
        )
        toggle.pack(side="left")
        refresh.pack(side="left", padx=10)
        doctor_button.pack(side="left")
        footer = ttk.Label(
            frame,
            text="Automation continues when this window is hidden or exited.",
            style="Manager.Footer.TLabel",
        )
        footer.pack(anchor="w", pady=(14, 0))
        busy = tk.BooleanVar(value=False)
        events: queue.Queue[tuple[str, Any]] = queue.Queue()
        tray_events: queue.Queue[str] = queue.Queue()
        latest: dict[str, Any] = {"enabled": False}
        closing = {"requested": False, "destroyed": False}

        def present(status: Mapping[str, Any]) -> None:
            latest.clear()
            latest.update(status)
            variables["automation"].set(
                {"on": "On", "paused": "Paused", "attention": "Needs attention"}.get(
                    status.get("automation"), "Needs attention"
                )
            )
            variables["expires"].set(
                _local_time(_utc_epoch(status["nextExpiresAtUtc"]))
                if status.get("nextExpiresAtUtc")
                else "No reservation"
            )
            variables["process"].set(
                _local_time(_utc_epoch(status["nextProcessAtUtc"]))
                if status.get("nextProcessAtUtc")
                else "No reservation"
            )
            variables["cli"].set(
                {
                    "compatible": "Compatible",
                    "pending": "Not checked",
                    "attention": "Needs attention",
                }.get(status.get("cliStatus"), "Needs attention")
            )
            variables["clock"].set(
                {
                    "corrected": "Corrected locally",
                    "synchronized": "Synchronized",
                    "unknown": "Not checked",
                    "attention": "Needs attention",
                }.get(status.get("timeStatus"), "Needs attention")
            )
            last = status.get("lastResult")
            variables["result"].set(
                str(last.get("state")) if isinstance(last, Mapping) else "No history"
            )
            variables["reservation"].set(
                {
                    "scheduled": "Scheduled",
                    "preparing": "Preparing",
                    "waiting": "Waiting safely",
                    "none": "No reservation",
                    "attention": "Needs attention",
                }.get(status.get("reservationStatus"), "Needs attention")
            )
            for name, label in value_labels.items():
                label.configure(
                    style=f"Manager.{_ui_tone_for_text(variables[name].get())}.Status.TLabel"
                )
            toggle.configure(
                text="Pause Automatic Use" if status.get("enabled") else "Start Automatic Use"
            )
            code = status.get("blockedCode")
            message = ERROR_MESSAGES.get(code, str(code)) if code else ""
            if code and status.get("enabled"):
                message += " Next check within 30 min while signed in."
            footer.configure(
                text=message or "Automation continues when this window is hidden or exited.",
                wraplength=505,
            )

        def worker(kind: str) -> None:
            try:
                if kind == "enable":
                    result = controller.enable()
                elif kind == "pause":
                    result = controller.pause()
                elif kind == "sync":
                    result = controller.sync()
                elif kind == "doctor":
                    result = controller.doctor()
                else:
                    result = controller.bootstrap_status()
                events.put((kind, result))
            except Exception as error:
                code = error.code if isinstance(error, ManagerError) else "UNEXPECTED_ERROR"
                events.put(("error", code))

        def start(kind: str) -> None:
            if busy.get() or closing["requested"]:
                return
            busy.set(True)
            for button in (toggle, refresh, doctor_button):
                button.state(["disabled"])
            threading.Thread(target=worker, args=(kind,), daemon=True).start()

        def restore_window() -> None:
            if closing["destroyed"]:
                return
            root.deiconify()
            with contextlib.suppress(tk.TclError):
                if root.state() == "iconic":
                    root.state("normal")
            root.lift()
            root.after_idle(root.focus_force)

        def shutdown_ui() -> None:
            if closing["destroyed"]:
                return
            closing["destroyed"] = True
            lease.clear_ready()
            if tray is not None:
                tray.stop()
            with contextlib.suppress(tk.TclError):
                root.destroy()

        def request_exit() -> None:
            closing["requested"] = True
            with contextlib.suppress(tk.TclError):
                root.withdraw()
            if not busy.get():
                shutdown_ui()

        def hide_to_tray() -> None:
            if tray is not None and tray.running:
                root.withdraw()
            else:
                # Never leave an invisible UI behind if Explorer rejected the
                # tray icon. Automation itself remains independent of this UI.
                shutdown_ui()

        def poll_results() -> None:
            try:
                kind, value = events.get_nowait()
            except queue.Empty:
                if not closing["destroyed"]:
                    root.after(100, poll_results)
                return
            busy.set(False)
            if not closing["requested"]:
                for button in (toggle, refresh, doctor_button):
                    button.state(["!disabled"])
            if kind == "error":
                if not closing["requested"]:
                    messagebox.showerror(
                        "Needs Attention",
                        ERROR_MESSAGES.get(
                            str(value),
                            "A problem occurred while running the safety checks.",
                        ),
                    )
            elif kind == "doctor":
                report = value
                if not closing["requested"]:
                    if report["healthy"]:
                        messagebox.showinfo(
                            "Troubleshoot and Logs",
                            f"All safety checks passed.\n\nLog location:\n{controller.root / 'logs'}",
                        )
                    else:
                        rendered = "\n".join(
                            ERROR_MESSAGES.get(code, code) for code in report["issues"]
                        )
                        messagebox.showwarning(
                            "Troubleshoot and Logs",
                            f"{rendered}\n\nLog location:\n{controller.root / 'logs'}",
                        )
                    present(report["status"])
            elif not closing["requested"]:
                present(value)
            if closing["requested"]:
                shutdown_ui()
            elif not closing["destroyed"]:
                root.after(100, poll_results)

        def poll_tray_events() -> None:
            if lease.ready_published and (tray is None or not tray.running):
                lease.clear_ready()
                restore_window()
            while True:
                try:
                    action = tray_events.get_nowait()
                except queue.Empty:
                    break
                if action == "open":
                    restore_window()
                elif action == "check":
                    start("sync")
                elif action == "toggle":
                    start("pause" if latest.get("enabled") else "enable")
                elif action == "exit":
                    request_exit()
            if not closing["destroyed"]:
                root.after(100, poll_tray_events)

        def policy_revision() -> int | None:
            try:
                return (controller.state_dir / "policy.json").stat().st_mtime_ns
            except OSError:
                return None

        last_revision = policy_revision()

        def poll_show_request() -> None:
            nonlocal last_revision
            if lease.consume_show_request():
                restore_window()
            revision = policy_revision()
            if (revision != last_revision and not busy.get() and not closing["requested"]
                    and not (controller.state_dir / "enrollment.json").exists()):
                last_revision = revision
                start("status")
            if not closing["destroyed"]:
                root.after(250, poll_show_request)

        toggle.configure(
            command=lambda: start("pause" if latest.get("enabled") else "enable")
        )
        refresh.configure(command=lambda: start("sync"))
        doctor_button.configure(command=lambda: start("doctor"))
        tray = NativeTrayIcon(
            on_open=lambda: tray_events.put("open"),
            on_check=lambda: tray_events.put("check"),
            on_toggle=lambda: tray_events.put("toggle"),
            on_exit=lambda: tray_events.put("exit"),
            is_enabled=lambda: bool(latest.get("enabled")),
        )
        if tray.start():
            try:
                lease.publish_ready(Path(__file__).resolve())
            except ManagerError:
                # If the handshake cannot be recorded, keep the manager
                # visible and do not offer a tray-only close path.
                tray.stop()
                tray = None
        root.protocol("WM_DELETE_WINDOW", hide_to_tray)
        root.after(100, poll_results)
        root.after(100, poll_tray_events)
        root.after(250, poll_show_request)
        root.after(100, lambda: start("status"))
        root.mainloop()
        return 0
    finally:
        if tray is not None:
            tray.stop()
        if root is not None:
            with contextlib.suppress(Exception):
                root.destroy()
        lease.release()


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Manage automatic use of Codex usage limit resets")
    parser.add_argument("--version", action="version", version=f"%(prog)s {APP_VERSION}")
    parser.add_argument("--root", type=Path, help=argparse.SUPPRESS)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("ui", help="open the manager interface when available")
    commands.add_parser("enable", help="enable continuous automatic scheduling")
    commands.add_parser("pause", help="pause automation and cancel the active one-shot")
    sync = commands.add_parser("sync", help="check health and reconcile the next one-shot")
    sync.add_argument("--scheduled", action="store_true", help=argparse.SUPPRESS)
    status = commands.add_parser("status", help="show sanitized automatic-use status")
    status.add_argument("--json", action="store_true")
    status.add_argument("--install-bootstrap", action="store_true", help=argparse.SUPPRESS)
    commands.add_parser("doctor", help="run safety diagnostics and refresh sanitized status")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    try:
        controller = Controller((args.root or _default_root()).resolve())
        if args.command == "ui":
            return run_ui(controller)
        if args.command == "enable":
            result = controller.enable()
        elif args.command == "pause":
            result = controller.pause()
        elif args.command == "sync":
            result = controller.sync(scheduled=args.scheduled)
        elif args.command == "status":
            result = controller.install_bootstrap() if args.install_bootstrap else controller.bootstrap_status()
        elif args.command == "doctor":
            report = controller.doctor()
            _console_print(
                "All safety checks passed."
                if report["healthy"]
                else "One or more safety checks need attention."
            )
            for issue in report["issues"]:
                _console_print(f"- {ERROR_MESSAGES.get(issue, issue)}")
            return 0 if report["healthy"] else 1
        else:
            raise ManagerError("UNKNOWN_COMMAND")
        if args.command == "status" and args.json:
            _console_print(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True))
        elif not (sys.platform.startswith("linux") and args.command == "sync"
                  and args.scheduled and result.get("automation") in {"on", "paused"}):
            _console_print(_human_status(result))
        if args.command == "status" and args.install_bootstrap:
            return 0
        return 0 if result.get("automation") != "attention" else 1
    except ManagerError as error:
        detail = ERROR_MESSAGES[error.code] if error.code == "RETIRED_PYTHON_UNVERIFIED" else ""
        if sys.platform.startswith("linux") and args.command == "pause" and error.code == "CONTROLLER_BUSY":
            detail = "Pause was not applied. Retry when the current check finishes."
        _console_print(f"error: {error.code} {detail}".rstrip(), error=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
