#!/usr/bin/env python3
"""Fail-closed guard for one-shot Codex usage limit reset use.

The guard only talks to the local Codex app-server.  It never reads
``auth.json`` and never persists a raw usage limit reset identifier.
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import copy
import hashlib
import heapq
import json
from concurrent.futures import ThreadPoolExecutor
import math
import os
import platform
import queue
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Iterable, Mapping, Sequence


UTC = timezone.utc
APP_VERSION = "3.0.0-beta.14"
LEGACY_MANIFEST_SCHEMA_VERSION = 1
MANIFEST_SCHEMA_VERSION = 2
WINDOWS_MANIFEST_VERSION = 3
# Standalone readers share this byte limit. Typical jobs are about 1 KiB;
# leave room for long UTF-8 runtime paths without bounding the policy history.
MANIFEST_MAX_BYTES = 256 * 1024
SUPPORTED_MANIFEST_SCHEMA_VERSIONS = {
    WINDOWS_MANIFEST_VERSION,
    LEGACY_MANIFEST_SCHEMA_VERSION,
    MANIFEST_SCHEMA_VERSION,
}
MINIMUM_CODEX_VERSION = (0, 144, 1)
TASK_START_LEAD_SECONDS = 345
WINDOWS_START_LEAD = 525
PROCESS_LEAD_SECONDS = 300
CUTOFF_LEAD_SECONDS = 15
ARM_MINIMUM_MARGIN_SECONDS = 600
NOTHING_RETRY_SECONDS = 15
MAX_AMBIGUOUS_REPLAYS = 2
UNIX_SECONDS_LIMIT = 253_402_300_800  # Start of year 10000, exclusive.
DEFAULT_REQUEST_TIMEOUT_SECONDS = 15.0
CONSUME_METHOD = "account/rateLimitResetCredit/consume"
CONSUME_OUTCOMES = {
    "reset": "success",
    "alreadyRedeemed": "success",
    "nothingToReset": "retry",
    "noCredit": "abort",
}
OFFICIAL_NPM_REGISTRY = "https://registry.npmjs.org/"
OFFICIAL_CODEX_REPOSITORY = "https://github.com/openai/codex"
OFFICIAL_CODEX_WORKFLOW = ".github/workflows/rust-release.yml"
SYSTEMD_CONSUME_TIMER_RE = re.compile(
    r"codex-reset-consume-[0-9a-f]{12}-[0-9a-f]{8}\.timer"
)
LINUX_LIVE_SYSTEM_PATH = "/usr/bin:/bin"
SYSTEMD_TRIGGER_SETTLE_SECONDS = 30
SYSTEMD_BUS_RETRY_DELAYS = (0.25, 0.5)
# Every wait before the first request ends at the cutoff. The second limit keeps
# a clock that moved back from outlasting TimeoutStartSec=10min in the service.
LINUX_PRE_DISPATCH_WAIT_SECONDS = 540.0
DISPATCH_LOCK_POLL_SECONDS = 0.5
DISPATCH_LOCK_CANCEL_POLLS = 10
PRE_DISPATCH_RETRY_MAX_SECONDS = 15.0
# Codex app-server codes for an internal or upstream failure and for overload.
READ_RPC_METHODS = ("account/read", "account/rateLimits/read")
TRANSIENT_READ_RPC_CODES = {-32603, -32001}
AUTHENTICATION_ERROR_RE = re.compile(
    r"40[13]|unauthori[sz]|forbidden|authenticat|log ?in|logged in|sign in|token", re.I | re.ASCII
)
SENSITIVE_KEYS = {
    "authorization",
    "accesstoken",
    "access_token",
    "refreshtoken",
    "refresh_token",
    "creditid",
    "credit_id",
    "idempotencykey",
    "idempotency_key",
    "email",
    "token",
}
TERMINAL_STATES = {
    "SUCCEEDED",
    "NO_ACTION",
    "FAILED",
    "INDETERMINATE",
    "DISARMED",
    "CLEANED",
}
EXECUTION_PHASES = {"preDispatch", "postDispatch"}
EXECUTION_KEYS = {"phase", "result", "failureCode", "terminalAt"}

# These values are persisted and consumed by the manager. Keep them stable and
# deliberately less specific than exception messages, which may change.
FAILURE_PRE_DISPATCH_GUARD = "PRE_DISPATCH_GUARD_ERROR"
FAILURE_PRE_DISPATCH_PROTOCOL = "PRE_DISPATCH_PROTOCOL_ERROR"
FAILURE_PRE_DISPATCH_RPC = "PRE_DISPATCH_RPC_ERROR"
FAILURE_PRE_DISPATCH_TRANSPORT = "PRE_DISPATCH_TRANSPORT_ERROR"
FAILURE_PRE_DISPATCH_CLI = "PRE_DISPATCH_CLI_VALIDATION"
FAILURE_PRE_DISPATCH_TASK = "PRE_DISPATCH_TASK_CONTRACT"
FAILURE_PRE_DISPATCH_TASK_QUERY = "PRE_DISPATCH_TASK_QUERY_TIMEOUT"
FAILURE_PRE_DISPATCH_BUS = "PRE_DISPATCH_TASK_QUERY_BUS_UNAVAILABLE"
FAILURE_PRE_DISPATCH_TIME = "PRE_DISPATCH_TIME_SYNC"
FAILURE_PRE_DISPATCH_ACCOUNT = "PRE_DISPATCH_ACCOUNT_MISMATCH"
FAILURE_PRE_DISPATCH_INVENTORY = "PRE_DISPATCH_INVENTORY_INVALID"
FAILURE_PRE_DISPATCH_CUTOFF = "PRE_DISPATCH_CUTOFF"
FAILURE_POST_DISPATCH_UNCONFIRMED = "POST_DISPATCH_UNCONFIRMED"
FAILURE_POST_DISPATCH_TRANSPORT = "POST_DISPATCH_TRANSPORT_AMBIGUOUS"
FAILURE_POST_DISPATCH_RPC = "POST_DISPATCH_RPC_AMBIGUOUS"
FAILURE_POST_DISPATCH_PROTOCOL = "POST_DISPATCH_PROTOCOL_ERROR"
FAILURE_POST_DISPATCH_RESPONSE = "POST_DISPATCH_RESPONSE_CONTRACT"
FAILURE_POST_DISPATCH_NO_CREDIT = "POST_DISPATCH_NO_CREDIT"
FAILURE_POST_DISPATCH_NOTHING = "POST_DISPATCH_NOTHING_TO_RESET"
FAILURE_POST_DISPATCH_TIME = "POST_DISPATCH_TIME_SYNC"
FAILURE_POST_DISPATCH_ACCOUNT = "POST_DISPATCH_ACCOUNT_MISMATCH"
FAILURE_POST_DISPATCH_INVENTORY = "POST_DISPATCH_INVENTORY_INVALID"
FAILURE_USER_CANCELLED = "USER_CANCELLED"


def _subprocess_creationflags() -> int:
    """Hide child-process console windows while remaining portable."""
    return subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0


def _is_linux() -> bool:
    return os.name == "posix" and sys.platform.startswith("linux")


def _is_wsl() -> bool:
    if not _is_linux():
        return False
    if os.environ.get("WSL_INTEROP") or os.environ.get("WSL_DISTRO_NAME"):
        return True
    try:
        release = Path("/proc/sys/kernel/osrelease").read_text(
            encoding="utf-8", errors="replace"
        )
    except OSError:
        return False
    return "microsoft" in release.casefold()


def _assert_supported_linux_host() -> None:
    if not _is_linux():
        raise GuardError("Linux support requires a native Linux host")
    if _is_wsl():
        raise GuardError("WSL is not supported")


def _expected_app_server_platform() -> tuple[str, str]:
    if _is_linux():
        _assert_supported_linux_host()
        return ("unix", "linux")
    if os.name == "nt":
        return ("windows", "windows")
    raise GuardError("this operating system is not supported")


def _validate_app_server_platform(initialized: Mapping[str, Any]) -> None:
    expected_family, expected_os = _expected_app_server_platform()
    if (
        initialized.get("platformFamily") != expected_family
        or initialized.get("platformOs") != expected_os
    ):
        raise ProtocolError(
            f"app-server platform is not {expected_family}/{expected_os}"
        )


class GuardError(Exception):
    """A deterministic fail-closed guard error."""


class NpmVerificationError(GuardError):
    """A stage the installer can explain without forwarding npm output."""

    def __init__(self, stage: str, message: str):
        super().__init__(message)
        self.stage = stage


class MissingPinnedCredit(GuardError):
    """The exact ID is absent from a complete, validated inventory."""


class ProtocolError(GuardError):
    """The app-server protocol was malformed or changed."""


class SafetyCheckError(GuardError):
    """A guard error tagged with a stable safety-check category."""

    def __init__(self, check: str, message: str, *, transient: bool = False) -> None:
        super().__init__(message)
        self.check = check
        self.transient = transient


class DispatchLockBusyError(GuardError):
    """Another process of this installation holds dispatch.lock."""


class _SystemdTimerAdvanced(GuardError):
    """A restarted timer fired between the service and stamp reads."""


class _ConsumeCancelled(GuardError):
    """This job was cancelled before the next consume write started."""


class SystemdTriggerInProgressError(GuardError):
    """The one-shot timer fired and its service is still starting or running."""


class SystemdTriggerElapsedError(GuardError):
    """The one-shot timer elapsed without a terminal manifest result."""


class SystemdQueryTimeoutError(GuardError):
    """systemctl gave no answer in time, so the unit state is still unknown."""


class SystemdBusUnavailableError(GuardError):
    """A read-only query could not connect to the local user bus."""


class RetiredPythonError(GuardError):
    """The previous installation cannot attest to this job's interpreter."""


class RpcError(GuardError):
    """The app-server returned an RPC error."""

    def __init__(self, method: str, error: object, *, after_write: bool = True) -> None:
        super().__init__(f"app-server RPC failed for {method}")
        self.method = method
        self.error = error
        self.after_write = after_write


def _exact_rpc_error(payload: object) -> tuple[int, str] | None:
    if not isinstance(payload, Mapping) or set(payload) != {"code", "message"}:
        return None
    code, message = payload["code"], payload["message"]
    if type(code) is not int or not isinstance(message, str):
        return None
    return code, message


def _is_ambiguous_consume_timeout(error: RpcError) -> bool:
    """Recognize only the exact Codex 0.144.1 consume timeout contract."""
    return (
        error.method == CONSUME_METHOD
        and error.after_write
        and _exact_rpc_error(error.error) == (-32603, "rate limit reset consume timed out")
    )


class TransportError(GuardError):
    """The app-server transport ended or timed out."""

    def __init__(self, message: str, *, after_write: bool) -> None:
        super().__init__(message)
        self.after_write = after_write


class _BeforeStdinError(TransportError):
    """The transport rejected this request before calling stdin.write."""

    def __init__(self, message: str) -> None:
        super().__init__(message, after_write=False)


class _ConsumeRefused(TransportError):
    """The final local checks rejected the request before yielding to stdin."""

    def __init__(self, reason: GuardError) -> None:
        super().__init__("consume refused before write", after_write=False)
        self.reason = reason


@dataclass(frozen=True)
class CreditRecord:
    raw_id: str = field(repr=False)
    id_sha256: str
    expires_at: int | None
    granted_at: int
    reset_type: str
    status: str


@dataclass(frozen=True)
class AccountIdentity:
    raw_email: str = field(repr=False)
    email_sha256: str


@dataclass(frozen=True)
class BinaryInfo:
    path: str
    version: str
    sha256: str
    signer_subject: str | None = None


@dataclass(frozen=True)
class RunResult:
    state: str
    outcome: str | None = None
    message: str | None = None


class _Omit:
    pass


OMIT = _Omit()


def _is_int(value: object) -> bool:
    return type(value) is int


def sha256_text(value: str) -> str:
    if not isinstance(value, str):
        raise GuardError("value to hash must be text")
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    try:
        with path.open("rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
    except OSError as error:
        raise GuardError(f"unable to hash pinned executable: {path}") from error
    return digest.hexdigest()


def hash_account_email(email: str) -> str:
    if not isinstance(email, str) or not email.strip():
        raise GuardError("ChatGPT account email is unavailable")
    return sha256_text(email.strip().casefold())


def _expect_exact_keys(value: Mapping[str, Any], allowed: set[str], label: str) -> None:
    unknown = set(value) - allowed
    if unknown:
        raise GuardError(f"{label} contains unsupported fields")


_CREDIT_DETAIL_KEYS = {"id", "expiresAt", "grantedAt", "resetType", "status", "title", "description"}


def _credit_records(full_response: Mapping[str, Any]) -> list[CreditRecord]:
    if not isinstance(full_response, Mapping):
        raise GuardError("rate-limit response must be an object")
    summary = full_response.get("rateLimitResetCredits")
    if not isinstance(summary, Mapping):
        raise GuardError("usage limit reset summary is missing")
    _expect_exact_keys(dict(summary), {"availableCount", "credits"}, "usage limit reset summary")
    available_count = summary.get("availableCount")
    credits = summary.get("credits")
    if not _is_int(available_count) or available_count < 0:
        raise GuardError("availableCount must be a non-negative integer")
    if not isinstance(credits, list):
        raise GuardError("usage limit reset details are unavailable")
    if len(credits) != available_count:
        raise GuardError("usage limit reset details are incomplete or capped")

    result: list[CreditRecord] = []
    ids: set[str] = set()
    for row in credits:
        if not isinstance(row, Mapping):
            raise GuardError("usage limit reset detail must be an object")
        _expect_exact_keys(dict(row), _CREDIT_DETAIL_KEYS, "usage limit reset detail")
        if "expiresAt" not in row:
            raise GuardError("usage limit reset expiration is missing")
        raw_id = row.get("id")
        granted_at = row.get("grantedAt")
        expires_at = row.get("expiresAt")
        reset_type = row.get("resetType")
        status = row.get("status")
        title = row.get("title")
        description = row.get("description")
        if not isinstance(raw_id, str) or not raw_id or raw_id.strip() != raw_id:
            raise GuardError("usage limit reset ID is missing or blank")
        if raw_id in ids:
            raise GuardError("usage limit reset IDs are not unique")
        ids.add(raw_id)
        if not _is_int(granted_at) or not 0 < granted_at < UNIX_SECONDS_LIMIT:
            raise GuardError("grantedAt is invalid")
        if expires_at is not None and (
            not _is_int(expires_at) or not granted_at < expires_at < UNIX_SECONDS_LIMIT
        ):
            raise GuardError("expiresAt must be null or a valid time after grantedAt")
        if reset_type != "codexRateLimits":
            raise GuardError("unknown usage limit reset type")
        if status != "available":
            raise GuardError("usage limit reset is not available")
        if title is not None and not isinstance(title, str):
            raise GuardError("usage limit reset title has an unexpected type")
        if description is not None and not isinstance(description, str):
            raise GuardError("usage limit reset description has an unexpected type")
        result.append(
            CreditRecord(
                raw_id=raw_id,
                id_sha256=sha256_text(raw_id),
                expires_at=expires_at,
                granted_at=granted_at,
                reset_type=reset_type,
                status=status,
            )
        )
    return result


def select_unique_earliest_credit(full_rate_limits_response: Mapping[str, Any]) -> dict[str, Any]:
    records = _credit_records(full_rate_limits_response)
    finite = [record for record in records if record.expires_at is not None]
    if not finite:
        raise GuardError("no expiring usage limit reset is available")
    earliest_expiry = min(record.expires_at for record in finite)
    earliest = [record for record in finite if record.expires_at == earliest_expiry]
    if len(earliest) != 1:
        raise GuardError("the earliest expiration is not unique")
    chosen = earliest[0]
    return {
        "id": chosen.raw_id,
        "expiresAt": chosen.expires_at,
        "grantedAt": chosen.granted_at,
        "resetType": chosen.reset_type,
        "status": chosen.status,
        "title": None,
        "description": None,
    }


def make_target_pin(credit: Mapping[str, Any]) -> dict[str, Any]:
    raw_id = credit.get("id")
    expires_at = credit.get("expiresAt")
    granted_at = credit.get("grantedAt")
    reset_type = credit.get("resetType")
    if not isinstance(raw_id, str) or not raw_id or raw_id.strip() != raw_id:
        raise GuardError("target usage limit reset ID is missing")
    if not _is_int(expires_at) or not 0 < expires_at < UNIX_SECONDS_LIMIT:
        raise GuardError("target usage limit reset must have a finite expiration")
    if not _is_int(granted_at) or not 0 < granted_at < expires_at:
        raise GuardError("target grantedAt is invalid")
    if reset_type != "codexRateLimits":
        raise GuardError("target reset type is unsupported")
    return {
        "creditIdSha256": sha256_text(raw_id),
        "expiresAt": expires_at,
        "grantedAt": granted_at,
        "resetType": reset_type,
    }


def _validate_target_pin(pin: Mapping[str, Any]) -> None:
    if set(pin) != {"creditIdSha256", "expiresAt", "grantedAt", "resetType"}:
        raise GuardError("target pin shape is invalid")
    digest = pin.get("creditIdSha256")
    if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise GuardError("target usage limit reset hash is invalid")
    if not _is_int(pin.get("expiresAt")) or not 0 < pin["expiresAt"] < UNIX_SECONDS_LIMIT:
        raise GuardError("target expiration is invalid")
    if not _is_int(pin.get("grantedAt")) or not 0 < pin["grantedAt"] < pin["expiresAt"]:
        raise GuardError("target grant time is invalid")
    if pin.get("resetType") != "codexRateLimits":
        raise GuardError("target reset type is invalid")


def resolve_pinned_credit(full_rate_limits_response: Mapping[str, Any], pin: Mapping[str, Any]) -> str:
    _validate_target_pin(pin)
    records = _credit_records(full_rate_limits_response)
    matches = [record for record in records if record.id_sha256 == pin["creditIdSha256"]]
    if not matches:
        raise MissingPinnedCredit("the pinned usage limit reset is missing")
    if len(matches) != 1:
        raise GuardError("the pinned usage limit reset is missing or ambiguous")
    target = matches[0]
    if (
        target.expires_at != pin["expiresAt"]
        or target.granted_at != pin["grantedAt"]
        or target.reset_type != pin["resetType"]
        or target.status != "available"
    ):
        raise GuardError("the pinned usage limit reset metadata changed")
    finite = [record for record in records if record.expires_at is not None]
    if not finite:
        raise GuardError("no finite usage limit reset expiration is available")
    minimum = min(record.expires_at for record in finite)
    if target.expires_at != minimum:
        raise GuardError("a different usage limit reset expires earlier")
    if sum(1 for record in finite if record.expires_at == minimum) != 1:
        raise GuardError("the earliest expiration is tied")
    return target.raw_id


def _validate_replay_inventory(
    full_rate_limits_response: Mapping[str, Any],
    pin: Mapping[str, Any],
    raw_credit_id: str,
) -> None:
    """Validate an ambiguous replay without requiring the target to remain listed."""
    _validate_target_pin(pin)
    records = _credit_records(full_rate_limits_response)
    target_hash = sha256_text(raw_credit_id)
    if target_hash != pin["creditIdSha256"]:
        raise GuardError("in-memory target no longer matches the pin")
    matches = [record for record in records if record.id_sha256 == target_hash]
    if len(matches) > 1:
        raise GuardError("pinned target is duplicated during replay")
    if not matches:
        return
    target = matches[0]
    if (
        target.expires_at != pin["expiresAt"]
        or target.granted_at != pin["grantedAt"]
        or target.reset_type != pin["resetType"]
    ):
        raise GuardError("pinned target metadata changed during replay")
    finite = [record for record in records if record.expires_at is not None]
    minimum = min(record.expires_at for record in finite)
    if target.expires_at != minimum or sum(
        1 for record in finite if record.expires_at == minimum
    ) != 1:
        raise GuardError("target is no longer uniquely earliest during replay")


def validate_account_pin(account_response: Mapping[str, Any], expected_email_sha256: str) -> None:
    if not isinstance(account_response, Mapping):
        raise GuardError("account response must be an object")
    account = account_response.get("account")
    if not isinstance(account, Mapping) or account.get("type") != "chatgpt":
        raise GuardError("the active account is not a ChatGPT account")
    email = account.get("email")
    if hash_account_email(email) != expected_email_sha256:
        raise GuardError("the active ChatGPT account changed")
    plan_type = account.get("planType")
    if plan_type is not None and not isinstance(plan_type, str):
        raise GuardError("account plan type has an unexpected shape")


def _account_identity(account_response: Mapping[str, Any]) -> AccountIdentity:
    if not isinstance(account_response, Mapping):
        raise GuardError("account response must be an object")
    account = account_response.get("account")
    if not isinstance(account, Mapping) or account.get("type") != "chatgpt":
        raise GuardError("ChatGPT login is required")
    email = account.get("email")
    if not isinstance(email, str) or not email.strip():
        raise GuardError("ChatGPT account email is unavailable")
    return AccountIdentity(raw_email=email, email_sha256=hash_account_email(email))


def validate_binary_pin(expected: Mapping[str, Any], observed: Mapping[str, Any]) -> None:
    required = {"path", "version", "sha256"}
    for pin in (expected, observed):
        if not isinstance(pin, Mapping) or not all(
            isinstance(pin.get(k), str) and pin[k] for k in required
        ):
            raise GuardError("binary pin is incomplete")
    expected_path = os.path.normcase(os.path.normpath(expected["path"]))
    observed_path = os.path.normcase(os.path.normpath(observed["path"]))
    if expected_path != observed_path:
        raise GuardError("Codex executable path changed")
    if expected["version"] != observed["version"]:
        raise GuardError("Codex CLI version changed")
    if expected["sha256"].casefold() != observed["sha256"].casefold():
        raise GuardError("Codex executable hash changed")


def build_consume_params(credit_id: str, idempotency_key: str) -> dict[str, str]:
    if not isinstance(credit_id, str) or not credit_id.strip():
        raise GuardError("creditId is required and cannot be blank")
    if not isinstance(idempotency_key, str) or not idempotency_key.strip():
        raise GuardError("idempotencyKey is required and cannot be blank")
    try:
        parsed = uuid.UUID(idempotency_key)
    except (ValueError, AttributeError) as error:
        raise GuardError("idempotencyKey must be a UUID") from error
    if parsed.version != 4:
        raise GuardError("idempotencyKey must be a UUIDv4")
    return {"creditId": credit_id, "idempotencyKey": idempotency_key}


def classify_consume_result(
    result: Mapping[str, Any], *, had_ambiguous_transport: bool = False
) -> str:
    if not isinstance(result, Mapping) or set(result) != {"outcome"}:
        raise GuardError("consume response shape changed")
    outcome = result["outcome"]
    if not isinstance(outcome, str):
        raise GuardError("consume outcome must be a string")
    action = CONSUME_OUTCOMES.get(outcome)
    if had_ambiguous_transport and action != "success":
        return "indeterminate"
    if action is None:
        raise GuardError("consume returned an unknown outcome")
    return action


def next_retry_at(now: datetime, expires_at: datetime) -> datetime | None:
    if now.tzinfo is None or expires_at.tzinfo is None:
        raise GuardError("retry timestamps must be timezone-aware")
    now_utc = now.astimezone(UTC)
    expires_utc = expires_at.astimezone(UTC)
    cutoff = expires_utc - timedelta(seconds=CUTOFF_LEAD_SECONDS)
    next_epoch = (math.floor(now_utc.timestamp() / NOTHING_RETRY_SECONDS) + 1) * NOTHING_RETRY_SECONDS
    candidate = datetime.fromtimestamp(next_epoch, UTC)
    if candidate >= cutoff:
        return None
    return candidate


def transport_failure_action(
    replays_used: int,
    *,
    have_in_memory_credit_id: bool,
    now: datetime,
    expires_at: datetime,
) -> str:
    if now.tzinfo is None or expires_at.tzinfo is None:
        raise GuardError("transport timestamps must be timezone-aware")
    cutoff = expires_at.astimezone(UTC) - timedelta(seconds=CUTOFF_LEAD_SECONDS)
    if (
        not have_in_memory_credit_id
        or replays_used >= MAX_AMBIGUOUS_REPLAYS
        or now.astimezone(UTC) >= cutoff
    ):
        return "indeterminate"
    return "replay"


def _redact_object(value: Any) -> Any:
    if isinstance(value, Mapping):
        result: dict[str, Any] = {}
        for key, item in value.items():
            normalized = str(key).replace("-", "").replace("_", "").casefold()
            sensitive = {
                name.replace("-", "").replace("_", "").casefold()
                for name in SENSITIVE_KEYS
            }
            result[str(key)] = "[REDACTED]" if normalized in sensitive else _redact_object(item)
        return result
    if isinstance(value, (list, tuple)):
        return [_redact_object(item) for item in value]
    return value


def redact_for_log(value: Any, secrets: Iterable[str] = ()) -> str:
    if isinstance(value, str):
        rendered = value
    else:
        rendered = json.dumps(_redact_object(copy.deepcopy(value)), ensure_ascii=False, sort_keys=True)
    for secret in secrets:
        if isinstance(secret, str) and secret.strip():
            rendered = rendered.replace(secret, "[REDACTED]")
    return rendered


def _iso_utc(epoch_seconds: int) -> str:
    return datetime.fromtimestamp(epoch_seconds, UTC).strftime("%Y-%m-%dT%H:%M:%SZ")


def _parse_iso_utc(value: str) -> int:
    if not isinstance(value, str) or not value.endswith("Z"):
        raise GuardError("UTC schedule timestamp is invalid")
    try:
        parsed = datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=UTC)
    except ValueError as error:
        raise GuardError("UTC schedule timestamp is invalid") from error
    return int(parsed.timestamp())


def _atomic_write_json(path: Path, value: Mapping[str, Any]) -> None:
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


def _load_json(path: Path, *, manifest: bool = True) -> dict[str, Any]:
    try:
        if manifest:
            with path.open("rb") as stream:
                data = stream.read(MANIFEST_MAX_BYTES + 1)
            if len(data) > MANIFEST_MAX_BYTES:
                raise GuardError("manifest exceeds the size limit")
            value = json.loads(data.decode("utf-8"))
        else:
            value = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as error:
        raise GuardError(f"manifest not found: {path}") from error
    except (OSError, ValueError, RecursionError) as error:
        raise GuardError(f"unable to read manifest: {path}") from error
    if not isinstance(value, dict):
        raise GuardError("manifest must contain an object")
    return value


def _validate_manifest(manifest: Mapping[str, Any]) -> None:
    base_required = {
        "schemaVersion",
        "jobId",
        "createdAtUtc",
        "armed",
        "state",
        "target",
        "account",
        "runtime",
        "schedule",
        "task",
    }
    schema_version = manifest.get("schemaVersion")
    if type(schema_version) is not int or schema_version not in SUPPORTED_MANIFEST_SCHEMA_VERSIONS:
        raise GuardError("manifest schema version is unsupported")
    required = set(base_required)
    if schema_version == LEGACY_MANIFEST_SCHEMA_VERSION:
        required.add("idempotencyKey")
    else:
        required.add("execution")
    if set(manifest) != required:
        raise GuardError("manifest shape changed")
    try:
        uuid.UUID(str(manifest.get("jobId")))
    except ValueError as error:
        raise GuardError("manifest job identifier is invalid") from error
    if schema_version == LEGACY_MANIFEST_SCHEMA_VERSION:
        try:
            key = uuid.UUID(str(manifest.get("idempotencyKey")))
        except ValueError as error:
            raise GuardError("manifest idempotency key is invalid") from error
        if key.version != 4:
            raise GuardError("manifest idempotency key is not UUIDv4")
    if type(manifest.get("armed")) is not bool:
        raise GuardError("manifest armed flag is invalid")
    if not isinstance(manifest.get("state"), str):
        raise GuardError("manifest state is invalid")
    target = manifest.get("target")
    if not isinstance(target, Mapping):
        raise GuardError("manifest target is invalid")
    _validate_target_pin(target)
    account = manifest.get("account")
    if not isinstance(account, Mapping) or set(account) != {"emailSha256"}:
        raise GuardError("manifest account pin is invalid")
    if not re.fullmatch(r"[0-9a-f]{64}", str(account.get("emailSha256"))):
        raise GuardError("manifest account hash is invalid")
    runtime = manifest.get("runtime")
    runtime_keys = {"codexHome", "codexExe", "codexVersion", "codexSha256", "signerSubject"}
    if not isinstance(runtime, Mapping) or set(runtime) != runtime_keys:
        raise GuardError("manifest runtime pin is invalid")
    if not all(isinstance(runtime.get(key), str) and runtime[key] for key in runtime_keys):
        raise GuardError("manifest runtime pin is incomplete")
    schedule = manifest.get("schedule")
    schedule_keys = {
        "triggerAtUtc",
        "processAtUtc",
        "cutoffAtUtc",
        "expiresAtUtc",
    }
    if not isinstance(schedule, Mapping) or set(schedule) != schedule_keys:
        raise GuardError("manifest schedule is invalid")
    trigger = _parse_iso_utc(schedule["triggerAtUtc"])
    process = _parse_iso_utc(schedule["processAtUtc"])
    cutoff = _parse_iso_utc(schedule["cutoffAtUtc"])
    expires = _parse_iso_utc(schedule["expiresAtUtc"])
    if (
        trigger != expires - (WINDOWS_START_LEAD if schema_version == 3 else TASK_START_LEAD_SECONDS)
        or process != expires - PROCESS_LEAD_SECONDS
        or cutoff != expires - CUTOFF_LEAD_SECONDS
        or expires != target["expiresAt"]
    ):
        raise GuardError("manifest schedule does not match target expiration")
    task = manifest.get("task")
    if not isinstance(task, Mapping) or set(task) != {"name"}:
        raise GuardError("manifest task record is invalid")
    if task.get("name") is not None and not isinstance(task.get("name"), str):
        raise GuardError("manifest task name is invalid")
    if manifest.get("armed") and not isinstance(task.get("name"), str):
        raise GuardError("armed manifest has no Scheduled Task name")
    if schema_version >= 2:
        execution = manifest.get("execution")
        if not isinstance(execution, Mapping) or set(execution) != EXECUTION_KEYS:
            raise GuardError("manifest execution metadata is invalid")
        phase = execution.get("phase")
        result = execution.get("result")
        failure_code = execution.get("failureCode")
        terminal_at = execution.get("terminalAt")
        if phase not in EXECUTION_PHASES:
            raise GuardError("manifest execution phase is invalid")
        if result is not None and result not in TERMINAL_STATES:
            raise GuardError("manifest execution result is invalid")
        if failure_code is not None and (
            not isinstance(failure_code, str)
            or re.fullmatch(r"[A-Z][A-Z0-9_]{2,63}", failure_code) is None
        ):
            raise GuardError("manifest execution failure code is invalid")
        if result is None:
            if failure_code is not None or terminal_at is not None:
                raise GuardError("nonterminal execution metadata contains a terminal value")
            if manifest.get("state") in TERMINAL_STATES:
                raise GuardError("terminal manifest has no execution result")
        else:
            if result != manifest.get("state") or not isinstance(terminal_at, str):
                raise GuardError("terminal execution metadata does not match manifest state")
            _parse_iso_utc(terminal_at)


def _manifest_runtime_pin(manifest: Mapping[str, Any]) -> dict[str, str]:
    runtime = manifest["runtime"]
    return {
        "path": runtime["codexExe"],
        "version": runtime["codexVersion"],
        "sha256": runtime["codexSha256"],
    }


def _log_path(manifest_path: Path, manifest: Mapping[str, Any]) -> Path:
    base = (
        manifest_path.parent.parent
        if manifest_path.parent.name.casefold() in {"config", "manifests"}
        else manifest_path.parent
    )
    return base / "logs" / f"{manifest['jobId']}.jsonl"


def _cancel_path(manifest_path: Path) -> Path:
    return manifest_path.with_suffix(manifest_path.suffix + ".cancel")


def _request_cancellation(manifest_path: Path, manifest: Mapping[str, Any]) -> None:
    # Direct disarm shares the manager's pause/write boundary.
    with _ConsumeWriteLock(manifest_path) if _is_linux() else contextlib.nullcontext():
        if _is_linux() and _cancellation_requested(manifest_path, manifest):
            return  # Controller.pause already published the marker.
        _atomic_write_json(
            _cancel_path(manifest_path),
            {
                "schemaVersion": 1,
                "jobId": manifest.get("jobId"),
                "requestedAtUtc": _iso_utc(int(time.time())),
            },
        )


def _cancellation_requested(manifest_path: Path, manifest: Mapping[str, Any]) -> bool:
    path = _cancel_path(manifest_path)
    if _is_linux() and path.is_symlink():
        raise GuardError("invalid cancellation marker")
    if not path.exists():
        return False
    if _is_linux():
        marker = _load_json(path, manifest=False)
        if (set(marker) != {"schemaVersion", "jobId", "requestedAtUtc"}
                or type(marker["schemaVersion"]) is not int or marker["schemaVersion"] != 1
                or marker["jobId"] != manifest["jobId"]):
            raise GuardError("invalid cancellation marker")
        _parse_iso_utc(marker["requestedAtUtc"])
        return True
    try:
        marker = _load_json(path, manifest=False)
    except GuardError:
        return True
    return marker.get("jobId") == manifest.get("jobId")


LOG_MAX_BYTES = 2_000_000
LOG_MAX_AGE = 90 * 86400
_JOB_LOG = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\.jsonl", re.ASCII | re.I)


def _log_timestamp(row: bytes, fallback: int) -> int:
    if len(row) < len(b'{"atUtc":""}'):
        return fallback
    try:
        # Normal JSONL from both writers has this unambiguous UTF-8 prefix.
        # Keep json.loads' encoding detection for BOMs and older encodings.
        if row.startswith(b'{"'):
            value = json.loads(row.decode("utf-8", "surrogatepass"))
        elif b"{" in row:
            value = json.loads(row)
        else:
            return fallback
        stamp = value.get("atUtc") if isinstance(value, dict) else None
        if isinstance(stamp, str) and stamp.endswith("Z"):
            return int(datetime.fromisoformat(stamp).timestamp())
    except (ValueError, OverflowError, OSError, RecursionError):
        pass
    return fallback


def _linux_log_name(path: Path) -> bool:
    return path.name == "manager.jsonl" or _JOB_LOG.fullmatch(path.name) is not None


def _linux_logs(directory: Path) -> Iterable[tuple[Path, os.stat_result]]:
    for path in directory.iterdir():
        if not _linux_log_name(path):
            continue
        meta = path.lstat()
        if stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1:
            yield path, meta


def _linux_log_rows(path: Path, meta: os.stat_result, limit: int) -> Iterable[tuple[int, bytes]]:
    fallback = int(meta.st_mtime)
    with path.open("rb") as stream:
        while row := stream.readline(limit + 1):
            if len(row) > limit:
                while row and not row.endswith(b"\n"):
                    row = stream.readline(65536)
                continue
            if not row.endswith(b"\n") and stream.tell() != meta.st_size:
                raise OSError("incomplete log read")
            if not row.isspace():
                yield _log_timestamp(row, fallback), row
        if stream.tell() != meta.st_size:
            raise OSError("log size changed during read")


def _same_linux_log(path: Path, before: os.stat_result | None) -> bool:
    try:
        current = path.lstat()
    except FileNotFoundError:
        return before is None
    return (
        before is not None and os.path.samestat(before, current) and current.st_nlink == 1
        and current.st_size == before.st_size and current.st_mtime_ns == before.st_mtime_ns
        and current.st_ctime_ns == before.st_ctime_ns
    )


def _append_linux_log(
    path: Path, before: os.stat_result | None, data: bytes, *, cached: bool = False,
) -> bool:
    flags = os.O_APPEND | os.O_RDWR | getattr(os, "O_NOFOLLOW", 0)
    if before is None:
        flags |= os.O_CREAT | os.O_EXCL
    with os.fdopen(os.open(path, flags, 0o600), "a+b") as stream:
        info = os.fstat(stream.fileno())
        if info.st_nlink != 1 or not stat.S_ISREG(info.st_mode):
            raise OSError("invalid log file")
        if before is not None and (not os.path.samestat(before, info) or not _same_linux_log(path, before)):
            raise OSError("log changed before append")
        if cached and info.st_size:
            stream.seek(-1, os.SEEK_END)
            tail = stream.read(1)
            if not tail:
                raise OSError("incomplete log read")
            if tail != b"\n":
                return False  # Recompute the budget including the missing separator.
        stream.write(data)
    return True


def _trim_linux_logs(
    directory: Path, now: int, limit: int = LOG_MAX_BYTES, *, pending: tuple[Path, bytes] | None = None,
) -> int:
    """Keep complete records across both writers and return the next expiry check."""
    # Include the event in the normal age and whole-row selection without
    # publishing anything until every required read has succeeded.
    files: dict[Path, os.stat_result | None] = dict(_linux_logs(directory))
    on_disk = sum(meta.st_size for meta in files.values() if meta is not None)
    target, extra = pending or (None, b"")
    if len(extra) > limit:
        return now
    current = files.setdefault(target, None) if target is not None else None
    prior = current.st_size if current is not None else 0
    # Reserve a possible missing newline when sizing the timestamp index.
    total = on_disk + len(extra) + (1 if prior else 0)
    separator = b""

    def rows(path: Path, meta: os.stat_result | None) -> Iterable[tuple[int, bytes]]:
        nonlocal separator
        if meta is not None:
            if path != target:
                yield from _linux_log_rows(path, meta, limit)
                return
            for stamp, row in _linux_log_rows(path, meta, limit):
                if not row.endswith(b"\n"):
                    separator = b"\n"
                    row += separator
                    if len(row) > limit:
                        continue
                yield stamp, row
        yield _log_timestamp(extra, now), extra

    deadline = now + 86400
    sizes: dict[int, int] = {}
    stamps: list[int] = []
    size = 0
    cutoff = now - LOG_MAX_AGE
    for path, meta in files.items():
        for stamp, row in rows(path, meta):
            if stamp < cutoff:
                continue
            size += len(row)
            if total <= limit:
                # The age check alone needs no timestamp index.
                deadline = min(deadline, stamp + LOG_MAX_AGE + 1)
                continue
            if stamp not in sizes:
                heapq.heappush(stamps, stamp)
                sizes[stamp] = 0
            sizes[stamp] += len(row)
            if size >= limit:
                # Drop whole seconds only when newer records alone fill the budget.
                while size - sizes[stamps[0]] >= limit:
                    size -= sizes.pop(heapq.heappop(stamps))
                cutoff = stamps[0]

    if any(not _same_linux_log(path, meta) for path, meta in files.items()):
        return now
    if total <= limit and size == on_disk + len(separator) + len(extra):
        if target is not None:
            _append_linux_log(target, current, separator + extra)
        return deadline

    # At the boundary second, evict complete rows in first-seen order. Never
    # backfill a gap with an older row. Finish all reads before changing any file.
    del sizes, stamps
    excess = size - limit
    remaining = limit
    changes: list[tuple[Path, bytearray]] = []
    writer = None
    for path, meta in files.items():
        data = bytearray()
        for stamp, row in rows(path, meta):
            if stamp < cutoff:
                continue
            if stamp == cutoff and excess > 0:
                excess -= len(row)
                continue
            if len(row) > remaining:
                return now  # The source changed between scans.
            remaining -= len(row)
            data.extend(row)
            deadline = min(deadline, stamp + LOG_MAX_AGE + 1)
        if path == target:
            if data or meta is not None:
                writer = (path, data)
        elif meta is not None and len(data) != meta.st_size:
            changes.append((path, data))

    if any(not _same_linux_log(path, meta) for path, meta in files.items()):
        return now
    if writer is not None:
        # Publish as soon as the event fits. If an earlier reduction fails,
        # stop before the write. A later failure cannot lose the event.
        needed = on_disk - prior + len(writer[1]) - limit
        index = 0
        for path, data in changes:
            if needed <= 0:
                break
            before = files[path]
            if before is None:
                return now
            needed -= before.st_size - len(data)
            index += 1
        if needed > 0:
            return now
        changes.insert(index, writer)
    for path, data in changes:
        before = files[path]
        if path == target and len(data) == prior + len(separator) + len(extra):
            _append_linux_log(path, before, separator + extra)
            continue
        if before is None:
            return now
        if not data:
            if not _same_linux_log(path, before):
                return now
            path.unlink()
            continue
        descriptor, temporary = tempfile.mkstemp(dir=directory, suffix=".tmp")
        try:
            with os.fdopen(descriptor, "wb") as stream:
                stream.write(data)
                stream.flush()
                os.fsync(stream.fileno())
            # A sweep must not make malformed rows look younger on the next pass.
            os.utime(temporary, ns=(before.st_atime_ns, before.st_mtime_ns))
            if not _same_linux_log(path, before):
                return now
            os.replace(temporary, path)
        finally:
            Path(temporary).unlink(missing_ok=True)
    return deadline


def _append_or_trim_linux_log(path: Path, now: int, rendered: str, deadline: int, checked_ns: int) -> int:
    if not _linux_log_name(path):
        return now
    data = (rendered + "\n").encode("utf-8")
    if len(data) > LOG_MAX_BYTES:
        return now
    # Cache the next expiry, never the available space. A permissions change
    # can invalidate the last successful read without changing the file size.
    if now < deadline <= now + 86400 and path.parent.stat().st_mtime_ns <= checked_ns:
        current = None
        size = len(data)
        for candidate, entry in _linux_logs(path.parent):
            size += entry.st_size
            if size > LOG_MAX_BYTES or max(entry.st_mtime_ns, entry.st_ctime_ns) > checked_ns:
                break
            if candidate == path:
                current = entry
        else:
            if current is not None and _append_linux_log(path, current, data, cached=True):
                return deadline
    return _trim_linux_logs(path.parent, now, LOG_MAX_BYTES, pending=(path, data))


def linux_log_issue(path: Path) -> str | None:
    """Read the last maintenance result for doctor without creating or updating files."""
    marker = path.parent.parent / "state" / "logs.lock"
    issue = "LOG_RECORDS_MAY_BE_MISSING"
    try:
        info = marker.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            return issue
        with marker.open("rb") as stream:
            stream.seek(1)
            return None if stream.read(32).isdigit() else issue
    except FileNotFoundError:
        return None
    except OSError:
        return issue


def _write_linux_log(path: Path, now: int, rendered: str | None, marker: Any) -> None:
    meta = os.fstat(marker.fileno())
    if meta.st_nlink != 1:
        return
    # The leading zero is reserved for ManifestLock. A non-numeric suffix
    # also forces older guards to retry maintenance on the next quiet sync.
    marker.seek(1)
    saved = marker.read(32)
    deadline = int(saved) if saved.isdigit() else 0
    try:
        if rendered is not None:
            deadline = _append_or_trim_linux_log(path, now, rendered, deadline, meta.st_mtime_ns)
        elif now < deadline <= now + 86400:
            return
        else:
            deadline = _trim_linux_logs(path.parent, now, LOG_MAX_BYTES)
    except (OSError, UnicodeError):
        deadline = now
    marker.truncate(1)
    marker.write(str(deadline).encode("ascii") if deadline > now else b"!")
    marker.flush()


def maintain_linux_logs(path: Path, now: int, rendered: str | None = None) -> None:
    """Serialize both writers. On quiet days the scheduled sync handles expiry."""
    directory = path.parent
    lock = ManifestLock(directory.parent / "state" / "logs")
    try:
        if rendered is None and not directory.exists():
            return
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        if not stat.S_ISDIR(directory.lstat().st_mode) or lock.path.is_symlink():
            return
        for attempt in range(21):
            try:
                with lock:
                    _write_linux_log(path, now, rendered, lock.stream)
                    return
            except GuardError:
                if rendered is None or attempt == 20:
                    return
                time.sleep(0.01)
    except OSError:
        # Logging is best effort and must never affect the dispatch result.
        return


def _log_event(manifest_path: Path, manifest: Mapping[str, Any], event: str, **fields: Any) -> None:
    now = int(time.time())
    payload = {
        "atUtc": _iso_utc(now),
        "jobId": manifest.get("jobId"),
        "event": event,
        **fields,
    }
    rendered = redact_for_log(payload, secrets=(str(manifest.get("idempotencyKey", "")),))
    path = _log_path(manifest_path, manifest)
    if _is_linux():
        maintain_linux_logs(path, now, rendered)
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8", newline="\n") as stream:
        stream.write(rendered + "\n")


def _update_manifest_state(
    path: Path,
    manifest: dict[str, Any],
    state: str,
    *,
    armed: bool | None = None,
    phase: str | None = None,
    failure_code: str | None = None,
) -> None:
    manifest["state"] = state
    if armed is not None:
        manifest["armed"] = armed
    if manifest["schemaVersion"] >= 2:
        execution = manifest["execution"]
        if phase is not None:
            if phase not in EXECUTION_PHASES:
                raise GuardError("internal execution phase is invalid")
            execution["phase"] = phase
        if state in TERMINAL_STATES:
            execution["result"] = state
            execution["failureCode"] = failure_code
            execution["terminalAt"] = _iso_utc(int(time.time()))
        else:
            execution["result"] = None
            execution["failureCode"] = None
            execution["terminalAt"] = None
    _atomic_write_json(path, manifest)


class ManifestLock:
    def __init__(self, manifest_path: Path) -> None:
        self.path = manifest_path.with_suffix(manifest_path.suffix + ".lock")
        self.stream: Any = None

    def __enter__(self) -> "ManifestLock":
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

                msvcrt.locking(self.stream.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(self.stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            self.stream.close()
            raise GuardError("another guard instance is already running") from error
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


def dispatch_lock_path(manifest_path: Path) -> Path:
    """Return the global live-dispatch lock path for an installation root."""
    resolved = manifest_path.resolve()
    base = (
        resolved.parent.parent
        if resolved.parent.name.casefold() in {"config", "manifests"}
        else resolved.parent
    )
    return base / "state" / "dispatch.lock"


class DispatchLock:
    """Cross-process lock shared by every manifest in one installation."""

    blocking = False

    def __init__(self, manifest_path: Path) -> None:
        self.path = dispatch_lock_path(manifest_path)
        self.stream: Any = None

    def __enter__(self) -> "DispatchLock":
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
            if self.blocking or (os.name != "nt" and not isinstance(error, BlockingIOError)):
                raise GuardError("could not acquire dispatch lock") from error
            raise DispatchLockBusyError(
                "another live guard is already dispatching"
            ) from error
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


class _ConsumeWriteLock(DispatchLock):
    """Leaf lock shared with Controller.pause. Never wait for a reply under it."""

    blocking = True

    def __init__(self, manifest_path: Path) -> None:
        super().__init__(manifest_path)
        self.path = self.path.with_name("consume.lock")


class AppServerTransport:
    """Newline-delimited Codex app-server client with response-ID demux."""

    def __init__(
        self,
        exe: Path,
        codex_home: Path,
        request_timeout: float = DEFAULT_REQUEST_TIMEOUT_SECONDS,
        *,
        command: Sequence[str] | None = None,
        extra_env: Mapping[str, str] | None = None,
    ) -> None:
        self.exe = exe
        self.codex_home = codex_home.expanduser().resolve()
        self.request_timeout = request_timeout
        self.command = list(command) if command is not None else [str(exe), "app-server", "--stdio"]
        self.extra_env = dict(extra_env or {})
        self.process: subprocess.Popen[str] | None = None
        self._write_lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._pending: dict[int, queue.Queue[Any]] = {}
        self._expired_ids: set[int] = set()
        self._next_id = 1
        self._fatal: Exception | None = None
        self._stderr_tail: list[str] = []
        self._readers: list[threading.Thread] = []
        self.notifications_seen = 0
        self.linux_launch_stamp: tuple[int, ...] | None = None

    @contextlib.contextmanager
    def _launch_options(self):
        if self.linux_launch_stamp is None:
            yield {}
            return
        # Execute the inspected file, even if npm renames the path between
        # this check and exec. Keep the approved path as argv[0].
        try:
            fd = os.open(self.exe, getattr(os, "O_PATH", os.O_RDONLY) | getattr(os, "O_NOFOLLOW", 0))
        except OSError as error:
            raise SafetyCheckError("cli", "cannot open the approved Codex CLI") from error
        try:
            try:
                info = os.fstat(fd)
                stamp = _linux_binary_stamp(self.exe)
                if stamp != self.linux_launch_stamp or (info.st_dev, info.st_ino) != stamp[:2]:
                    raise GuardError("pinned Codex executable changed before launch")
            except (OSError, GuardError) as error:
                raise SafetyCheckError("cli", "Codex CLI changed before launch") from error
            yield {"executable": f"/proc/self/fd/{fd}", "pass_fds": (fd,)}
        finally:
            os.close(fd)

    def start(self) -> Mapping[str, Any]:
        if self.process is not None:
            raise GuardError("app-server is already running")
        env = os.environ.copy()
        env["CODEX_HOME"] = str(self.codex_home)
        env.update(self.extra_env)
        with self._launch_options() as options:
            self._launch(env, options)
        return self._initialize()

    def _launch(self, env: Mapping[str, str], options: Mapping[str, Any]) -> None:
        try:
            self.process = subprocess.Popen(
                self.command,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                bufsize=1,
                env=env,
                creationflags=_subprocess_creationflags(),
                **options,
            )
        except OSError as error:
            raise TransportError("unable to start Codex app-server", after_write=False) from error

    def _initialize(self) -> Mapping[str, Any]:
        self._readers = [
            threading.Thread(target=loop, args=(self.process,), name=name, daemon=True)
            for loop, name in ((self._stdout_loop, "codex-guard-stdout"),
                               (self._stderr_loop, "codex-guard-stderr"))
        ]
        for reader in self._readers:
            reader.start()
        initialized = self.request(
            "initialize",
            {
                "clientInfo": {
                    "name": "codex-reset-credit-guard",
                    "title": "Codex Usage Limit Reset Guard",
                    "version": APP_VERSION,
                }
            },
        )
        if not isinstance(initialized, Mapping):
            raise ProtocolError("initialize result must be an object")
        _validate_app_server_platform(initialized)
        if os.path.normcase(os.path.normpath(str(initialized.get("codexHome")))) != os.path.normcase(
            os.path.normpath(str(self.codex_home))
        ):
            raise ProtocolError("app-server CODEX_HOME changed")
        self.notify("initialized")
        return initialized

    def _stdout_loop(self, process: subprocess.Popen[str]) -> None:
        assert process.stdout is not None
        try:
            for line in process.stdout:
                if self.process is not process:
                    return
                try:
                    message = json.loads(line)
                except json.JSONDecodeError as error:
                    self._set_fatal(ProtocolError("app-server emitted non-JSON stdout"))
                    return
                if not isinstance(message, dict):
                    self._set_fatal(ProtocolError("app-server emitted a non-object message"))
                    return
                if "id" in message and "method" not in message:
                    request_id = message.get("id")
                    if not _is_int(request_id):
                        self._set_fatal(ProtocolError("app-server response ID is invalid"))
                        return
                    with self._pending_lock:
                        response_queue = self._pending.get(request_id)
                        if response_queue is None and request_id in self._expired_ids:
                            self._expired_ids.discard(request_id)
                            continue
                    if response_queue is None:
                        self._set_fatal(ProtocolError("app-server returned an unsolicited response"))
                        return
                    response_queue.put(message)
                elif (isinstance(message.get("method"), str) and "id" not in message
                      and "result" not in message and "error" not in message):
                    self.notifications_seen += 1
                else:
                    self._set_fatal(ProtocolError("unexpected app-server message shape"))
                    return
        except Exception:  # pragma: no cover - OS pipe failure
            if self.process is process:
                self._set_fatal(ProtocolError("app-server stdout reader failed"))
        finally:
            if self.process is process and self._fatal is None:
                self._set_fatal(TransportError("app-server stdout closed", after_write=True))

    def _stderr_loop(self, process: subprocess.Popen[str]) -> None:
        assert process.stderr is not None
        try:
            for line in process.stderr:
                self._stderr_tail.append(line.rstrip())
                if len(self._stderr_tail) > 20:
                    del self._stderr_tail[0]
        except (OSError, ValueError):
            if self.process is process:
                self._set_fatal(ProtocolError("app-server stderr reader failed"))

    def _set_fatal(self, error: Exception) -> None:
        if self._fatal is None:
            self._fatal = error
        with self._pending_lock:
            pending = list(self._pending.values())
        for response_queue in pending:
            with contextlib.suppress(queue.Full):
                response_queue.put_nowait(error)

    def _request_process(self, expected: subprocess.Popen[str] | None = None) -> subprocess.Popen[str]:
        process = self.process
        if self._fatal is not None:
            raise _BeforeStdinError("app-server transport is unhealthy") from self._fatal
        if process is None or process.stdin is None:
            raise _BeforeStdinError("app-server is not running")
        if expected is not None and process is not expected:
            raise _BeforeStdinError("app-server process changed")
        return process

    def request(
        self,
        method: str,
        params: Mapping[str, Any] | None | _Omit = OMIT,
        *,
        timeout: float | None = None,
        write_guard: contextlib.AbstractContextManager | None = None,
    ) -> Any:
        process = self._request_process()
        with self._pending_lock:
            request_id = self._next_id
            self._next_id += 1
            response_queue: queue.Queue[Any] = queue.Queue(maxsize=2)
            self._pending[request_id] = response_queue
        message: dict[str, Any] = {"id": request_id, "method": method}
        if not isinstance(params, _Omit):
            message["params"] = params
        try:
            encoded = json.dumps(message, ensure_ascii=False, separators=(",", ":")) + "\n"
            with self._write_lock:
                self._request_process(process)
                with write_guard or contextlib.nullcontext():
                    # The reader may have failed while we waited for consent.
                    if write_guard is not None:
                        self._request_process(process)
                    try:
                        written = process.stdin.write(encoded)
                        if isinstance(written, int) and written != len(encoded):
                            raise TransportError("short app-server request write", after_write=True)
                        process.stdin.flush()
                    except (OSError, ValueError) as error:
                        raise TransportError("app-server request write failed", after_write=True) from error
            response = response_queue.get(timeout=timeout or self.request_timeout)
        except _ConsumeRefused as error:
            # A clock correction can reject the guard before the final reader
            # check. Never let it turn a protocol failure into a retry.
            if _is_transient_pre_dispatch_failure(error.reason):
                self._request_process(process)
            raise
        except queue.Empty as error:
            with self._pending_lock:
                self._pending.pop(request_id, None)
                self._expired_ids.add(request_id)
            raise TransportError("app-server request timed out", after_write=True) from error
        finally:
            with self._pending_lock:
                self._pending.pop(request_id, None)
        if isinstance(response, Exception):
            if isinstance(response, GuardError):
                raise response
            raise ProtocolError("app-server transport failed") from response
        if not isinstance(response, Mapping):
            raise ProtocolError("app-server response must be an object")
        if "error" in response:
            if set(response) != {"id", "error"} or (
                method in READ_RPC_METHODS and _exact_rpc_error(response["error"]) is None
            ):
                raise ProtocolError("app-server RPC error response shape changed")
            raise RpcError(method, response["error"], after_write=True)
        if set(response) != {"id", "result"}:
            raise ProtocolError("app-server response shape changed")
        return response["result"]

    def notify(self, method: str, params: Mapping[str, Any] | None | _Omit = OMIT) -> None:
        if self.process is None or self.process.stdin is None:
            raise TransportError("app-server is not running", after_write=False)
        message: dict[str, Any] = {"method": method}
        if not isinstance(params, _Omit):
            message["params"] = params
        try:
            with self._write_lock:
                self.process.stdin.write(json.dumps(message, separators=(",", ":")) + "\n")
                self.process.stdin.flush()
        except (BrokenPipeError, OSError) as error:
            raise TransportError("app-server notification write failed", after_write=True) from error

    def restart(self) -> Mapping[str, Any]:
        self.close()
        self._pending.clear()
        self._expired_ids.clear()
        self._fatal = None
        return self.start()

    def close(self) -> None:
        process = self.process
        self.process = None
        if process is None:
            return
        if process.stdin is not None:
            with contextlib.suppress(OSError):
                process.stdin.close()
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=2)
        # Let both readers drain their own pipes before closing the streams.
        # A restart must never let an old reader consume the new process's output.
        for reader in self._readers:
            reader.join(timeout=1.0)
        self._readers.clear()
        for stream in (process.stdout, process.stderr):
            if stream is not None:
                with contextlib.suppress(OSError):
                    stream.close()

    def __enter__(self) -> "AppServerTransport":
        self.start()
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.close()


def _read_account(transport: AppServerTransport) -> Mapping[str, Any]:
    result = transport.request("account/read", {"refreshToken": False})
    if not isinstance(result, Mapping):
        raise ProtocolError("account/read result must be an object")
    return result


def _read_rate_limits(transport: AppServerTransport) -> Mapping[str, Any]:
    result = transport.request("account/rateLimits/read")
    if not isinstance(result, Mapping):
        raise ProtocolError("account/rateLimits/read result must be an object")
    return result


def _consume_exact(
    transport: AppServerTransport, raw_credit_id: str, idempotency_key: str,
    *, write_guard: contextlib.AbstractContextManager | None = None,
) -> Mapping[str, Any]:
    params = build_consume_params(raw_credit_id, idempotency_key)
    options = {"write_guard": write_guard} if write_guard is not None else {}
    result = transport.request(CONSUME_METHOD, params, timeout=DEFAULT_REQUEST_TIMEOUT_SECONDS, **options)
    if not isinstance(result, Mapping):
        raise ProtocolError("consume result must be an object")
    return result


def _find_native_codex(explicit: str | None = None) -> Path:
    candidate = explicit or os.environ.get("CODEX_RESET_GUARD_CODEX_PATH")
    if candidate:
        unresolved = Path(candidate).expanduser()
        if _is_linux() and unresolved.is_symlink():
            raise GuardError("Codex native executable must not be a symbolic link")
        path = unresolved.resolve()
        if not path.is_file():
            raise GuardError(f"Codex executable not found: {path}")
        if _is_linux():
            discovered = _discover_global_linux_native_codex()
            if path != discovered:
                raise GuardError("explicit Codex path is not the unique global npm native binary")
        return path
    if _is_linux():
        return _discover_global_linux_native_codex()
    if os.name != "nt":
        raise GuardError("native Codex discovery is supported only on Windows and Linux")
    roots: list[Path] = []
    appdata = os.environ.get("APPDATA")
    if appdata:
        roots.append(Path(appdata) / "npm" / "node_modules" / "@openai" / "codex")
    for root in roots:
        if not root.is_dir():
            continue
        matches = [
            path
            for path in root.rglob("codex.exe")
            if "codex-win32" in str(path).casefold() and "vendor" in str(path).casefold()
        ]
        if len(matches) == 1:
            return matches[0].resolve()
        if len(matches) > 1:
            raise GuardError("multiple npm Codex native executables were found")
    raise GuardError("npm Codex native executable was not found")


def _discover_global_linux_native_codex() -> Path:
    _assert_supported_linux_host()
    package_root = _npm_global_root() / "@openai" / "codex"
    if not package_root.is_dir():
        raise GuardError("global npm @openai/codex package was not found")
    matches: list[Path] = []
    for path in package_root.rglob("codex"):
        if not path.is_file() or path.is_symlink():
            continue
        relative = str(path.relative_to(package_root)).replace("\\", "/")
        if re.fullmatch(
            r"node_modules/@openai/codex-linux-x64/vendor/"
            r"x86_64-unknown-linux-musl/bin/codex"
            r"|node_modules/@openai/codex-linux-arm64/vendor/"
            r"aarch64-unknown-linux-musl/bin/codex",
            relative,
        ):
            matches.append(path.resolve())
    if len(matches) != 1:
        if matches:
            raise GuardError("multiple npm Codex Linux native executables were found")
        raise GuardError("npm Codex Linux native executable was not found")
    # Compare to the root already discovered for this observation. The
    # independent post-RPC observation resolves the global root again.
    root, _ = _linux_native_package_root(matches[0], require_global=False)
    if root != package_root.resolve():
        raise GuardError("Codex executable is not in the global npm package")
    return matches[0]


def _linux_arch_label() -> str:
    machine = platform.machine().casefold()
    if machine in {"x86_64", "amd64"}:
        return "x64"
    if machine in {"aarch64", "arm64"}:
        return "arm64"
    raise GuardError("Linux Codex is supported only on x64 and arm64")


def _safe_linux_owner(metadata: os.stat_result, label: str) -> None:
    getuid = getattr(os, "getuid", None)
    if not callable(getuid) or metadata.st_uid not in {0, getuid()}:
        raise GuardError(f"{label} has an unexpected owner")


def _validate_safe_linux_path(
    path: Path, *, label: str, directory: bool, executable: bool = False
) -> None:
    if path.is_symlink():
        raise GuardError(f"{label} must not be a symbolic link")
    try:
        metadata = path.stat()
    except OSError as error:
        raise GuardError(f"{label} could not be inspected") from error
    if directory:
        if not stat.S_ISDIR(metadata.st_mode):
            raise GuardError(f"{label} is not a directory")
    elif not stat.S_ISREG(metadata.st_mode):
        raise GuardError(f"{label} is not a regular file")
    _safe_linux_owner(metadata, label)
    if metadata.st_mode & 0o022:
        raise GuardError(f"{label} is group- or world-writable")
    if executable and metadata.st_mode & 0o111 == 0:
        raise GuardError(f"{label} is not executable")


def _validate_npm_launcher_link(path: Path, label: str) -> None:
    try:
        link_metadata = path.lstat()
    except OSError as error:
        raise GuardError(f"{label} could not be inspected") from error
    _safe_linux_owner(link_metadata, label)
    if path.is_symlink():
        try:
            target = path.resolve(strict=True)
        except OSError as error:
            raise GuardError(f"{label} symbolic-link target is invalid") from error
        _validate_safe_linux_path(
            target,
            label=f"{label} symbolic-link target",
            directory=False,
            executable=True,
        )
        return
    _validate_safe_linux_path(
        path, label=label, directory=False, executable=True
    )


def _validated_npm_launcher() -> Path:
    _assert_supported_linux_host()
    if "CODEX_RESET_NPM" in os.environ:
        configured = os.environ["CODEX_RESET_NPM"]
        candidate = Path(configured).expanduser()
    else:
        discovered = shutil.which("npm")
        if not discovered:
            raise GuardError("npm is required to locate the global Codex package")
        candidate = Path(discovered)
    if not candidate.is_absolute() or candidate.name != "npm":
        raise GuardError("npm launcher must be an absolute path named npm")
    try:
        launcher_directory = candidate.parent.resolve(strict=True)
    except OSError as error:
        raise GuardError("npm launcher directory could not be resolved") from error
    _validate_safe_linux_path(
        launcher_directory,
        label="npm launcher directory",
        directory=True,
    )
    launcher = launcher_directory / "npm"
    _validate_npm_launcher_link(launcher, "npm launcher")
    _validate_npm_launcher_link(launcher_directory / "node", "npm node runtime")
    return launcher


def _npm_execution_env(npm: Path, base: Mapping[str, str] | None = None) -> dict[str, str]:
    env = dict(base if base is not None else os.environ)
    current_path = env.get("PATH", "")
    entries = [entry for entry in current_path.split(os.pathsep) if entry]
    launcher_directory = str(npm.parent)
    env["PATH"] = os.pathsep.join(
        [launcher_directory, *(entry for entry in entries if entry != launcher_directory)]
    )
    return env


def _npm_global_root() -> Path:
    npm = _validated_npm_launcher()
    try:
        completed = subprocess.run(
            [str(npm), "root", "-g"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=30,
            check=False,
            env=_npm_execution_env(npm),
            creationflags=_subprocess_creationflags(),
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise GuardError("unable to locate the global npm package root") from error
    lines = [line.strip() for line in completed.stdout.splitlines() if line.strip()]
    if completed.returncode != 0 or len(lines) != 1:
        raise GuardError("npm returned an invalid global package root")
    root = Path(lines[0]).expanduser()
    if not root.is_absolute():
        raise GuardError("npm global package root is not absolute")
    return root.resolve()


def _linux_native_package_root(
    exe: Path, *, require_global: bool
) -> tuple[Path, str]:
    _assert_supported_linux_host()
    unresolved = exe.expanduser()
    if unresolved.is_symlink():
        raise GuardError("Codex native executable must not be a symbolic link")
    resolved = unresolved.resolve()
    if not resolved.is_file():
        raise GuardError("Codex Linux native executable was not found")
    parts = resolved.parts
    package_root: Path | None = None
    for index in range(len(parts) - 2):
        if parts[index : index + 3] == ("node_modules", "@openai", "codex"):
            package_root = Path(*parts[: index + 3])
            break
    if package_root is None:
        raise GuardError("Codex executable is not inside the @openai/codex package")
    relative = str(resolved.relative_to(package_root)).replace("\\", "/")
    match = re.fullmatch(
        r"node_modules/@openai/codex-linux-(x64)/vendor/"
        r"x86_64-unknown-linux-musl/bin/codex"
        r"|node_modules/@openai/codex-linux-(arm64)/vendor/"
        r"aarch64-unknown-linux-musl/bin/codex",
        relative,
    )
    if match is None:
        raise GuardError("Codex executable is not the npm Linux native binary")
    arch = match.group(1) or match.group(2)
    if arch != _linux_arch_label():
        raise GuardError("Codex Linux native binary architecture does not match this host")
    if require_global:
        expected_root = (_npm_global_root() / "@openai" / "codex").resolve()
        if package_root.resolve() != expected_root:
            raise GuardError("Codex executable is not in the global npm package")
    _validate_linux_package_tree(package_root.resolve(), arch, resolved)
    return package_root.resolve(), arch


def _validate_linux_executable_security(resolved: Path) -> None:
    _validate_safe_linux_path(
        resolved,
        label="Codex Linux native binary",
        directory=False,
        executable=True,
    )


def _validate_linux_package_tree(
    package_root: Path, arch: str, native_binary: Path
) -> None:
    vendor_target = (
        "x86_64-unknown-linux-musl"
        if arch == "x64"
        else "aarch64-unknown-linux-musl"
    )
    native_root = (
        package_root / "node_modules" / "@openai" / f"codex-linux-{arch}"
    )
    directories = (
        package_root,
        package_root / "node_modules",
        package_root / "node_modules" / "@openai",
        native_root,
        native_root / "vendor",
        native_root / "vendor" / vendor_target,
        native_root / "vendor" / vendor_target / "bin",
    )
    for directory in directories:
        _validate_safe_linux_path(
            directory,
            label="Codex npm package directory",
            directory=True,
        )
    for metadata_path in (
        package_root / "package.json",
        native_root / "package.json",
    ):
        _validate_safe_linux_path(
            metadata_path,
            label="Codex npm package metadata",
            directory=False,
        )
    _validate_linux_executable_security(native_binary)


def _codex_version(exe: Path) -> str:
    try:
        completed = subprocess.run(
            [str(exe), "--version"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=15,
            check=False,
            creationflags=_subprocess_creationflags(),
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise GuardError("unable to read Codex CLI version") from error
    version = completed.stdout.strip()
    if completed.returncode != 0 or not re.fullmatch(r"codex-cli \d+\.\d+\.\d+(?:[-.][A-Za-z0-9.]+)?", version):
        raise GuardError("Codex CLI version output is unexpected")
    return version


def _authenticode_subject(exe: Path) -> str:
    if os.name != "nt":
        raise GuardError("Authenticode verification requires Windows")
    pwsh = shutil.which("pwsh") or shutil.which("powershell")
    if not pwsh:
        raise GuardError("PowerShell is required for Authenticode verification")
    env = os.environ.copy()
    env["CODEX_GUARD_VERIFY_PATH"] = str(exe)
    command = (
        "$s=Get-AuthenticodeSignature -LiteralPath $env:CODEX_GUARD_VERIFY_PATH;"
        "[pscustomobject]@{Status=[string]$s.Status;Subject=[string]$s.SignerCertificate.Subject}"
        "|ConvertTo-Json -Compress"
    )
    completed = subprocess.run(
        [pwsh, "-NoProfile", "-NonInteractive", "-Command", command],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
        env=env,
        creationflags=_subprocess_creationflags(),
    )
    if completed.returncode != 0:
        raise GuardError("Authenticode verification failed")
    try:
        result = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise GuardError("Authenticode result was malformed") from error
    status = result.get("Status") if isinstance(result, dict) else None
    subject = result.get("Subject") if isinstance(result, dict) else None
    if status != "Valid" or not isinstance(subject, str):
        raise GuardError("Codex executable does not have a valid OpenAI signature")
    _validate_openai_publisher_subject(subject)
    return subject


def _validate_openai_publisher_subject(subject: str) -> None:
    official_names = r"(?:OpenAI OpCo, LLC|OpenAI, L\.L\.C\.)"
    if not isinstance(subject, str) or re.search(
        rf"(?:^|,\s*)(?:CN|O)\s*=\s*\"?{official_names}\"?(?=\s*,|$)",
        subject,
        re.IGNORECASE,
    ) is None:
        raise GuardError("Codex Authenticode publisher is not an approved OpenAI identity")


def _npm_package_version_for_native(exe: Path) -> str:
    resolved = exe.resolve()
    if _is_linux():
        return _linux_local_package_version(resolved, require_global=True)
    parts = resolved.parts
    folded = [part.casefold() for part in parts]
    package_root: Path | None = None
    for index in range(len(parts) - 2):
        if folded[index : index + 3] == ["node_modules", "@openai", "codex"]:
            package_root = Path(*parts[: index + 3])
            break
    if package_root is None:
        raise GuardError("Codex executable is not inside the global @openai/codex package")
    relative = str(resolved.relative_to(package_root)).replace("\\", "/")
    if re.fullmatch(
        r"node_modules/@openai/codex-win32-(?:x64|arm64)/vendor/.+/bin/codex\.exe",
        relative,
        re.IGNORECASE,
    ) is None:
        raise GuardError("Codex executable is not the npm package native binary")
    try:
        package = json.loads((package_root / "package.json").read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError) as error:
        raise GuardError("Codex npm package metadata could not be read") from error
    version = package.get("version") if isinstance(package, Mapping) else None
    if not isinstance(version, str) or re.fullmatch(r"\d+\.\d+\.\d+", version) is None:
        raise GuardError("Codex npm package version is not a stable semantic version")
    return version


def _read_npm_package_metadata(path: Path) -> Mapping[str, Any]:
    try:
        package = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise GuardError("Codex npm package metadata could not be read") from error
    if not isinstance(package, Mapping):
        raise GuardError("Codex npm package metadata is invalid")
    return package


def _linux_local_package_version(exe: Path, *, require_global: bool) -> str:
    package_root, arch = _linux_native_package_root(
        exe, require_global=require_global
    )
    root_package = _read_npm_package_metadata(package_root / "package.json")
    native_package = _read_npm_package_metadata(
        package_root
        / "node_modules"
        / "@openai"
        / f"codex-linux-{arch}"
        / "package.json"
    )
    version = root_package.get("version")
    if (
        root_package.get("name") != "@openai/codex"
        or not isinstance(version, str)
        or re.fullmatch(r"\d+\.\d+\.\d+", version) is None
    ):
        raise GuardError("Codex root npm package identity is invalid")
    if (
        native_package.get("name") != "@openai/codex"
        or native_package.get("version") != f"{version}-linux-{arch}"
    ):
        raise GuardError("Codex native npm package identity does not match the root package")
    return version


def _linux_provenance_identity(version: str, commit: str) -> str:
    return (
        "npm-provenance:repo=openai/codex;"
        f"workflow={OFFICIAL_CODEX_WORKFLOW};"
        f"tag=rust-v{version};commit={commit}"
    )


def _validate_linux_provenance_subject(subject: str, version: str) -> str:
    pattern = re.compile(
        r"npm-provenance:repo=openai/codex;"
        r"workflow=\.github/workflows/rust-release\.yml;"
        rf"tag=rust-v{re.escape(version)};commit=([0-9a-f]{{40}})"
    )
    match = pattern.fullmatch(subject) if isinstance(subject, str) else None
    if match is None:
        raise GuardError("cached Codex npm provenance identity is invalid")
    return match.group(1)


def _decode_slsa_provenance(item: Mapping[str, Any], version: str) -> str:
    bundles = item.get("attestationBundles")
    if not isinstance(bundles, list) or not bundles:
        raise NpmVerificationError("evidence", "Codex npm provenance bundle is missing")
    slsa = [
        bundle
        for bundle in bundles
        if isinstance(bundle, Mapping)
        and bundle.get("predicateType") == "https://slsa.dev/provenance/v1"
    ]
    if len(slsa) != 1:
        raise GuardError("Codex npm provenance bundle is ambiguous")
    try:
        encoded = slsa[0]["bundle"]["dsseEnvelope"]["payload"]
        decoded = base64.b64decode(encoded, validate=True)
        statement = json.loads(decoded.decode("utf-8"))
    except (KeyError, TypeError, ValueError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise GuardError("Codex npm provenance statement is malformed") from error
    if not isinstance(statement, Mapping) or statement.get("predicateType") != "https://slsa.dev/provenance/v1":
        raise GuardError("Codex npm provenance predicate changed")
    package_version = item.get("version")
    subjects = statement.get("subject")
    expected_subject = f"pkg:npm/%40openai/codex@{package_version}"
    if not isinstance(subjects, list) or len(subjects) != 1:
        raise GuardError("Codex npm provenance subject is missing or ambiguous")
    subject = subjects[0]
    digest = subject.get("digest") if isinstance(subject, Mapping) else None
    if (
        not isinstance(subject, Mapping)
        or subject.get("name") != expected_subject
        or not isinstance(digest, Mapping)
        or re.fullmatch(r"[0-9a-f]{128}", str(digest.get("sha512", ""))) is None
    ):
        raise GuardError("Codex npm provenance subject changed")
    try:
        predicate = statement["predicate"]
        build = predicate["buildDefinition"]
        workflow = build["externalParameters"]["workflow"]
        dependencies = build["resolvedDependencies"]
    except (KeyError, TypeError) as error:
        raise GuardError("Codex npm provenance build definition is incomplete") from error
    if not isinstance(workflow, Mapping):
        raise GuardError("Codex npm provenance workflow is invalid")
    if (
        workflow.get("repository") != OFFICIAL_CODEX_REPOSITORY
        or str(workflow.get("path", "")).lstrip("/") != OFFICIAL_CODEX_WORKFLOW
        or workflow.get("ref") != f"refs/tags/rust-v{version}"
    ):
        raise GuardError("Codex npm provenance is not the approved OpenAI release workflow")
    if not isinstance(dependencies, list):
        raise GuardError("Codex npm provenance source dependency is invalid")
    expected_uri = (
        f"git+{OFFICIAL_CODEX_REPOSITORY}@refs/tags/rust-v{version}"
    )
    commits = []
    for dependency in dependencies:
        if not isinstance(dependency, Mapping) or dependency.get("uri") != expected_uri:
            continue
        digest = dependency.get("digest")
        commit = digest.get("gitCommit") if isinstance(digest, Mapping) else None
        if isinstance(commit, str) and re.fullmatch(r"[0-9a-f]{40}", commit):
            commits.append(commit)
    if len(commits) != 1:
        raise GuardError("Codex npm provenance source commit is missing or ambiguous")
    return commits[0]


def _validate_npm_audit_payload(
    payload: Mapping[str, Any], version: str, arch: str
) -> str:
    if payload.get("invalid") != [] or payload.get("missing") != []:
        raise GuardError("Codex npm signature or provenance verification failed")
    verified = payload.get("verified")
    if not isinstance(verified, list) or not verified:
        raise NpmVerificationError("evidence", "npm signature audit result is malformed")
    expected = {
        "node_modules/@openai/codex": version,
        f"node_modules/@openai/codex-linux-{arch}": f"{version}-linux-{arch}",
    }
    by_location: dict[str, Mapping[str, Any]] = {}
    for item in verified:
        if not isinstance(item, Mapping):
            raise GuardError("npm signature audit result is malformed")
        location = item.get("location")
        if not isinstance(location, str) or location in by_location:
            raise GuardError("npm signature audit locations are invalid")
        by_location[location] = item
    if set(by_location) != set(expected):
        raise GuardError("npm signature audit did not verify exactly the Codex packages")
    commits: list[str] = []
    for location, expected_version in expected.items():
        item = by_location[location]
        attestations = item.get("attestations")
        provenance = (
            attestations.get("provenance")
            if isinstance(attestations, Mapping)
            else None
        )
        if (
            item.get("name") != "@openai/codex"
            or item.get("version") != expected_version
            or item.get("registry") != OFFICIAL_NPM_REGISTRY
            or not isinstance(provenance, Mapping)
            or provenance.get("predicateType") != "https://slsa.dev/provenance/v1"
        ):
            raise GuardError("npm signature audit package identity changed")
        commits.append(_decode_slsa_provenance(item, version))
    if len(set(commits)) != 1:
        raise GuardError("Codex root and native npm packages have different source commits")
    return _linux_provenance_identity(version, commits[0])


def _isolated_npm_env(directory: Path, npm: Path) -> dict[str, str]:
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.upper().startswith("NPM_CONFIG_")
        and key.upper() not in {"NODE_AUTH_TOKEN", "NPM_TOKEN"}
    }
    empty_user = directory / "empty-user.npmrc"
    empty_global = directory / "empty-global.npmrc"
    empty_user.write_text("", encoding="utf-8")
    empty_global.write_text("", encoding="utf-8")
    env.update(
        {
            "NPM_CONFIG_USERCONFIG": str(empty_user),
            "NPM_CONFIG_GLOBALCONFIG": str(empty_global),
            "NPM_CONFIG_REGISTRY": OFFICIAL_NPM_REGISTRY,
            "NPM_CONFIG_IGNORE_SCRIPTS": "true",
            "NPM_CONFIG_AUDIT": "false",
            "NPM_CONFIG_FUND": "false",
            "NPM_CONFIG_CACHE": str(directory / "cache"),
        }
    )
    return _npm_execution_env(npm, env)


def observe_cli_pin(codex_path: str | None = None) -> dict[str, str]:
    """Return a cheap local npm/binary pin without network or app-server I/O."""
    exe = _find_native_codex(codex_path)
    package_version = (_linux_local_package_version(exe, require_global=False)
                       if _is_linux() else _npm_package_version_for_native(exe))
    version = _codex_version(exe)
    _stable_codex_version(version)
    if version != f"codex-cli {package_version}":
        raise GuardError("Codex npm package and native binary versions differ")
    return {
        "path": str(exe.resolve()),
        "version": version,
        "sha256": _sha256_file(exe.resolve()),
        "packageVersion": package_version,
    }


def _linux_binary_stamp(exe: Path) -> tuple[int, ...]:
    try:
        info = exe.stat(follow_symlinks=False)
    except OSError as error:
        raise GuardError("pinned Codex executable could not be inspected") from error
    if not stat.S_ISREG(info.st_mode):
        raise GuardError("pinned Codex executable is not a regular file")
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def observe_pinned_cli_pin(
    exact_path: str | Path, *, approved_runtime: Mapping[str, Any] | None = None
) -> dict[str, str]:
    """Observe one approved Linux npm binary without following the current global root."""
    _assert_supported_linux_host()
    unresolved = Path(exact_path).expanduser()
    if unresolved.is_symlink():
        raise GuardError("pinned Codex native executable must not be a symbolic link")
    exe = unresolved.resolve()
    package_version = _linux_local_package_version(exe, require_global=False)
    version = f"codex-cli {package_version}"
    _stable_codex_version(version)
    stamp = _linux_binary_stamp(exe)
    observed = {
        "path": str(exe),
        "version": version,
        "sha256": _sha256_file(exe),
        "packageVersion": package_version,
    }
    # The job owns its approval even if npm now points to a different root.
    # Never execute a replacement just to ask it for its version.
    if approved_runtime is not None:
        if observed["path"] != approved_runtime.get("codexExe"):
            raise GuardError("Codex executable path changed")
        _validated_linux_observation(observed, approved_runtime)
    if _linux_binary_stamp(exe) != stamp:
        raise GuardError("pinned Codex executable changed during hashing")
    if _codex_version(exe) != version:
        raise GuardError("pinned Codex binary and npm package versions differ")
    if _linux_binary_stamp(exe) != stamp:
        raise GuardError("pinned Codex executable changed during the version check")
    return observed


def validate_linux_cli_trust(codex_path: Path) -> dict[str, str]:
    """Verify a global Linux Codex binary against signed npm provenance."""
    if not _is_linux():
        raise GuardError("Linux npm provenance verification requires Linux")
    before = observe_cli_pin(str(codex_path))
    exe = Path(before["path"])
    _package_root, arch = _linux_native_package_root(exe, require_global=True)
    version = before["packageVersion"]
    npm = _validated_npm_launcher()
    with tempfile.TemporaryDirectory(prefix="codex-reset-npm-trust-") as directory_value:
        directory = Path(directory_value)
        with contextlib.suppress(OSError):
            directory.chmod(0o700)
        (directory / "package.json").write_text(
            json.dumps({"private": True}, separators=(",", ":")),
            encoding="utf-8",
        )
        env = _isolated_npm_env(directory, npm)
        try:
            installed = subprocess.run(
                [
                    str(npm),
                    "install",
                    "--ignore-scripts",
                    "--include=optional",
                    "--no-audit",
                    "--no-fund",
                    "--save-exact",
                    f"@openai/codex@{version}",
                ],
                cwd=directory,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=600,
                check=False,
                env=env,
                creationflags=_subprocess_creationflags(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise NpmVerificationError("install", "isolated Codex npm installation failed") from error
        if installed.returncode != 0:
            raise NpmVerificationError("install", "isolated Codex npm installation failed")
        vendor_target = (
            "x86_64-unknown-linux-musl"
            if arch == "x64"
            else "aarch64-unknown-linux-musl"
        )
        isolated_binary = (
            directory
            / "node_modules"
            / "@openai"
            / f"codex-linux-{arch}"
            / "vendor"
            / vendor_target
            / "bin"
            / "codex"
        )
        # npm may skip an optional native package without a non-zero exit
        # (for example, when unpacking it would exhaust the scratch volume).
        if not isolated_binary.is_file() or isolated_binary.is_symlink():
            raise NpmVerificationError("install", "isolated Codex Linux native package unavailable")
        try:
            audited = subprocess.run(
                [str(npm), "audit", "signatures", "--include-attestations", "--json"],
                cwd=directory,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=300,
                check=False,
                env=env,
                creationflags=_subprocess_creationflags(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise NpmVerificationError("audit", "npm signature and provenance audit failed") from error
        if audited.returncode != 0:
            raise NpmVerificationError("audit", "npm signature and provenance audit failed")
        try:
            audit_payload = json.loads(audited.stdout)
        except json.JSONDecodeError as error:
            raise NpmVerificationError("evidence", "npm signature audit result is malformed") from error
        if not isinstance(audit_payload, Mapping):
            raise NpmVerificationError("evidence", "npm signature audit result is malformed")
        signer_subject = _validate_npm_audit_payload(
            audit_payload, version, arch
        )
        if not isolated_binary.is_file() or isolated_binary.is_symlink():
            raise GuardError("isolated Codex Linux native binary is missing or ambiguous")
        if _sha256_file(isolated_binary) != before["sha256"]:
            raise GuardError("global Codex binary differs from the provenanced npm package")
    if _validated_npm_launcher() != npm:
        raise GuardError("npm launcher changed during Codex provenance verification")
    after = observe_cli_pin(str(exe))
    validate_binary_pin(before, after)
    return {
        "path": after["path"],
        "version": after["version"],
        "sha256": after["sha256"],
        "signerSubject": signer_subject,
    }


def _trusted_linux_binary_info(
    exe: Path, trusted_binary: Mapping[str, Any]
) -> BinaryInfo:
    return _validated_linux_observation(observe_cli_pin(str(exe)), trusted_binary)


def _validated_linux_observation(
    observed: Mapping[str, str], trusted_binary: Mapping[str, Any]
) -> BinaryInfo:
    required = {"codexExe", "codexVersion", "codexSha256", "signerSubject"}
    if not required.issubset(trusted_binary):
        raise GuardError("cached Codex approval is incomplete")
    expected = {
        "path": str(Path(str(trusted_binary["codexExe"])).expanduser().resolve()),
        "version": str(trusted_binary["codexVersion"]),
        "sha256": str(trusted_binary["codexSha256"]).lower(),
    }
    validate_binary_pin(expected, observed)
    subject = trusted_binary.get("signerSubject")
    if not isinstance(subject, str):
        raise GuardError("cached Codex npm provenance identity is invalid")
    _validate_linux_provenance_subject(subject, observed["packageVersion"])
    return BinaryInfo(
        path=observed["path"],
        version=observed["version"],
        sha256=observed["sha256"],
        signer_subject=subject,
    )


def _binary_info(exe: Path, *, verify_signature: bool = True) -> BinaryInfo:
    resolved = exe.resolve()
    if verify_signature and _is_linux():
        trusted = validate_linux_cli_trust(resolved)
        return BinaryInfo(
            path=trusted["path"],
            version=trusted["version"],
            sha256=trusted["sha256"],
            signer_subject=trusted["signerSubject"],
        )
    return BinaryInfo(
        path=str(resolved),
        version=_codex_version(resolved),
        sha256=_sha256_file(resolved),
        signer_subject=_authenticode_subject(resolved) if verify_signature else None,
    )


def _validate_cli_schema(exe: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="codex-reset-guard-schema-") as directory:
        try:
            completed = subprocess.run(
                [str(exe), "app-server", "generate-json-schema", "--out", directory],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=60,
                check=False,
                creationflags=_subprocess_creationflags(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise GuardError("Codex app-server schema generation failed") from error
        if completed.returncode != 0:
            raise GuardError("Codex app-server schema generation failed")
        base = Path(directory) / "v2"
        try:
            consume_params = json.loads(
                (base / "ConsumeAccountRateLimitResetCreditParams.json").read_text(encoding="utf-8")
            )
            consume_response = json.loads(
                (base / "ConsumeAccountRateLimitResetCreditResponse.json").read_text(encoding="utf-8")
            )
            rate_response = json.loads(
                (base / "GetAccountRateLimitsResponse.json").read_text(encoding="utf-8")
            )
        except (OSError, ValueError, RecursionError) as error:
            raise GuardError("Codex app-server schema bundle is incomplete") from error
        _check_rpc_contract(consume_params, consume_response, rate_response)


def _check_consume_schema(response: Mapping) -> None:
    # Keep this contract in sync with native/src/trust.rs and the live decoder.
    properties = response.get("properties")
    if (response.get("type") != "object" or response.get("required") != ["outcome"]
            or response.get("additionalProperties", False) is not False
            or any(k in response for k in ("patternProperties", "$ref", "allOf", "anyOf", "oneOf", "if"))
            or not isinstance(properties, Mapping) or set(properties) != {"outcome"}):
        raise GuardError("Codex consume response shape changed")

    outcome = properties["outcome"]
    if "$ref" in outcome:
        reference = outcome["$ref"]
        if (not isinstance(reference, str) or not reference.startswith("#/")
                or outcome.get("type", "string") != "string"
                or "enum" in outcome or "oneOf" in outcome):
            raise GuardError("Codex consume outcome reference changed")
        outcome = response
        for part in reference[2:].split("/"):
            outcome = outcome[part.replace("~1", "/").replace("~0", "~")]

    variants = outcome.get("oneOf", [outcome])
    if (outcome.get("type", "string") != "string" or not isinstance(variants, list)
            or ("oneOf" in outcome and "enum" in outcome)):
        raise GuardError("Codex consume outcome schema changed")
    values = []
    for variant in variants:
        names = variant["enum"]
        if (variant.get("type", "string") != "string" or not isinstance(names, list)
                or not names or not all(isinstance(name, str) for name in names)):
            raise GuardError("Codex consume outcome enum changed")
        values.extend(names)
    if sorted(values) != sorted(CONSUME_OUTCOMES):
        raise GuardError("Codex consume outcomes changed")


def _allows_credit_literal(field: Mapping, definitions: Mapping, expected: str) -> bool:
    # Older CLIs can leave the string open. An extended enum is also compatible.
    if "$ref" in field:
        ref = field["$ref"]
        if not isinstance(ref, str) or not ref.startswith("#/definitions/") or "enum" in field:
            return False
        field = definitions[ref.removeprefix("#/definitions/")]
    values = field.get("enum")
    return ("$ref" not in field
            and field.get("type", "string") in ("string", ["string", "null"], ["null", "string"])
            and ("enum" not in field or isinstance(values, list) and expected in values))


def _check_rpc_contract(params: Mapping, response: Mapping, rates: Mapping) -> None:
    # Validate fields and enum values, not words found in schema descriptions.
    try:
        props = params["properties"]
        if (props["creditId"]["type"] not in (["string", "null"], ["null", "string"], "string")
                or props["idempotencyKey"]["type"] != "string"
                or not {"idempotencyKey"} <= set(params["required"]) <= {"idempotencyKey", "creditId"}):
            raise GuardError("Codex exact-ID contract changed")
        _check_consume_schema(response)
        defs = rates["definitions"]
        summary = defs["RateLimitResetCreditsSummary"]["properties"]
        detail = defs["RateLimitResetCredit"]
        row = detail["properties"]
        required = detail.get("required", [])
        if (set(summary) != {"availableCount", "credits"}
                or summary["availableCount"]["type"] != "integer"
                or summary["credits"]["items"]["$ref"] != "#/definitions/RateLimitResetCredit"
                or not isinstance(required, list) or not set(required) <= _CREDIT_DETAIL_KEYS
                or row["id"]["type"] != "string" or row["grantedAt"]["type"] != "integer"
                or row["expiresAt"]["type"] not in (["integer", "null"], ["null", "integer"])
                or not _allows_credit_literal(row["status"], defs, "available")
                or not _allows_credit_literal(row["resetType"], defs, "codexRateLimits")):
            raise GuardError("Codex reset detail contract changed")
    except (KeyError, TypeError, AttributeError) as error:
        raise GuardError("Codex RPC schema is incomplete") from error


def _windows_sample(host: str) -> tuple[float, float]:
    # w32tm can report an NTP timeout in the CSV with exit code zero.
    # Retry a missing response only. Never average away a bad measurement.
    for attempt in range(3):
        try:
            return _read_windows_sample(host)
        except (TimeoutError, subprocess.TimeoutExpired) as error:
            if attempt == 2:
                raise GuardError("network clock did not reply") from error
            time.sleep(2 ** attempt)
    raise GuardError("network clock unavailable")


def _read_windows_sample(host: str) -> tuple[float, float]:
    # /rdtsc produces numeric CSV even on localized Windows installations.
    result = subprocess.run(
        ["w32tm", "/stripchart", f"/computer:{host}", "/samples:1", "/rdtsc"],
        capture_output=True, text=True, errors="replace", timeout=6, check=False,
        creationflags=_subprocess_creationflags(),
    )
    rows = re.findall(
        r"^\s*\d+,\s*\d+,\s*\d+,\s*([+-]?\d+[.,]\d+),\s*([+-]?\d+[.,]\d+)\s*$",
        result.stdout, re.MULTILINE,
    )
    if not rows and "0x800705b4" in result.stdout.lower():
        raise TimeoutError
    if result.returncode or len(rows) != 1:
        raise GuardError("invalid time measurement")
    delay, offset = rows[0]
    return float(delay.replace(",", ".")), float(offset.replace(",", "."))


def _windows_offset() -> float:
    try:
        with ThreadPoolExecutor(max_workers=2) as pool:
            samples = list(pool.map(_windows_sample, ("time.windows.com", "time.cloudflare.com")))
    except (OSError, subprocess.TimeoutExpired, ValueError) as error:
        raise GuardError("time measurement failed") from error
    if any(not (0 <= delay <= 1 and abs(offset) <= 180) for delay, offset in samples):
        raise GuardError("time measurement outside limits")
    first, second = (offset for _, offset in samples)
    if abs(first - second) > 1:
        raise GuardError("time measurements disagree")
    return (first + second) / 2


class VerifiedClock:
    """Process-local UTC estimate. Never apply an offset to the OS clock."""

    def __init__(self, wall: Callable[[], float] = time.time,
                 monotonic: Callable[[], float] = time.monotonic) -> None:
        self.wall = wall
        self.monotonic = monotonic
        self.offset = 0.0
        self.sampled: float | None = None
        self.baseline = 0.0
        self.last_read = 0.0
        self.state = "unknown"

    def verify(self, *, force: bool = False) -> str:
        tick = self.monotonic()
        wall = self.wall()
        # Sleep/resume can advance both clocks equally. Long gaps invalidate
        # the sample even when the wall-vs-monotonic delta stays unchanged.
        if (not force and self.sampled is not None and 0 <= tick - self.sampled < 60
                and 0 <= tick - self.last_read <= 32
                and abs(wall - self.baseline - (tick - self.sampled)) <= 1):
            self.last_read = tick
            return self.state
        self.sampled = None
        try:
            _os_time_status()
            offset = 0.0
            state = "synchronized"
        except (GuardError, OSError, subprocess.TimeoutExpired) as error:
            if sys.platform != "win32" or _is_linux():
                raise GuardError("system time unavailable") from error
            offset = _windows_offset()
            state = "corrected"
        if abs(self.wall() - wall - (self.monotonic() - tick)) > 1:
            raise GuardError("clock changed during verification")
        self.sampled = self.last_read = tick
        self.baseline = wall
        self.offset = offset
        self.state = state
        return state

    def now(self) -> float:
        self.verify()
        return self.wall() + self.offset


def _time_status() -> str:
    if _is_linux():
        return _os_time_status()
    return VerifiedClock().verify()


def _os_time_status() -> str:
    if _is_linux():
        _assert_supported_linux_host()
        loginctl = shutil.which("loginctl")
        geteuid = getattr(os, "geteuid", None)
        if not loginctl or not callable(geteuid):
            raise GuardError("loginctl is required to verify login-only Linux operation")
        try:
            linger = subprocess.run(
                [
                    loginctl,
                    "show-user",
                    str(geteuid()),
                    "-p",
                    "Linger",
                    "--value",
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=20,
                check=False,
                creationflags=_subprocess_creationflags(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise SafetyCheckError(
                "time", "Linux user lingering could not be checked", transient=True
            ) from error
        if linger.returncode != 0 or linger.stdout.strip() != "no":
            raise GuardError("Linux user lingering must be disabled")
        timedatectl = shutil.which("timedatectl")
        if not timedatectl:
            raise GuardError("timedatectl is required for Linux time verification")
        try:
            completed = subprocess.run(
                [timedatectl, "show", "-p", "NTPSynchronized", "--value"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=20,
                check=False,
                creationflags=_subprocess_creationflags(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise SafetyCheckError(
                "time",
                "Linux system time synchronization could not be checked",
                transient=True,
            ) from error
        if completed.returncode != 0 or completed.stdout.strip() != "yes":
            raise SafetyCheckError(
                "time", "Linux system time is not NTP synchronized", transient=True
            )
        return "NTPSynchronized=yes"
    if os.name != "nt":
        raise GuardError("system time verification is supported only on Windows and Linux")
    completed = subprocess.run(
        ["w32tm", "/query", "/status"],
        capture_output=True,
        text=True,
        encoding=None,
        errors="replace",
        timeout=20,
        check=False,
        creationflags=_subprocess_creationflags(),
    )
    output = (completed.stdout + "\n" + completed.stderr).strip()
    lowered = output.casefold()
    first_status_line = next((line for line in output.splitlines() if line.strip()), "")
    rejected = (
        "local cmos clock",
        "free-running system clock",
        "unsynchronized",
        "not synchronized",
        "동기화되지 않음",
        "마지막으로 동기화한 시간: 지정되지 않음",
    )
    leap_match = re.search(r":\s*([0-3])(?:\D|$)", first_status_line)
    leap_unsynchronized = leap_match is not None and leap_match.group(1) == "3"
    if (
        completed.returncode != 0
        or leap_match is None
        or leap_unsynchronized
        or re.search(r":\s*time\.windows\.com(?:,0x[0-9a-f]+)?\s*$", lowered, re.M) is None
        or any(marker in lowered for marker in rejected)
    ):
        raise GuardError("Windows Time is not synchronized to a trusted source")
    return output


def _observe_pinned_binary(manifest: Mapping[str, Any]) -> dict[str, str]:
    runtime = manifest["runtime"]
    exe = Path(runtime["codexExe"])
    if _is_linux():
        try:
            observed = observe_pinned_cli_pin(exe, approved_runtime=runtime)
        except (OSError, ValueError, RuntimeError) as error:
            raise GuardError("unable to verify the pinned Codex executable") from error
        return {
            "path": observed["path"],
            "version": observed["version"],
            "sha256": observed["sha256"],
        }
    info = _binary_info(exe, verify_signature=False)
    return {"path": info.path, "version": info.version, "sha256": info.sha256}


def _safe_probe_rows(response: Mapping[str, Any]) -> list[dict[str, Any]]:
    rows = []
    for record in _credit_records(response):
        rows.append(
            {
                "creditHashPrefix": record.id_sha256[:12],
                "expiresAtUtc": _iso_utc(record.expires_at) if record.expires_at else None,
                "grantedAtUtc": _iso_utc(record.granted_at),
                "resetType": record.reset_type,
                "status": record.status,
            }
        )
    return rows


def _safe_compatibility_rows(response: Mapping[str, Any]) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for record in _credit_records(response):
        rows.append(
            {
                "creditIdSha256": record.id_sha256,
                "expiresAt": record.expires_at,
                "expiresAtUtc": (
                    _iso_utc(record.expires_at) if record.expires_at is not None else None
                ),
                "processAtUtc": (
                    _iso_utc(record.expires_at - PROCESS_LEAD_SECONDS)
                    if record.expires_at is not None
                    else None
                ),
                "grantedAt": record.granted_at,
                "grantedAtUtc": _iso_utc(record.granted_at),
                "resetType": record.reset_type,
                "status": record.status,
            }
        )
    return rows


def _stable_codex_version(version_output: str) -> tuple[int, int, int]:
    match = re.fullmatch(
        r"codex-cli (0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)",
        version_output,
    )
    if match is None:
        raise GuardError("Codex CLI must be a stable semantic version")
    version = tuple(int(part) for part in match.groups())
    if version < MINIMUM_CODEX_VERSION:
        raise GuardError("Codex CLI is older than the minimum supported version")
    return version


def validate_cli_compatibility(
    codex_path: str | None = None,
    codex_home: Path | None = None,
    expected_account_email_sha256: str | None = None,
    *,
    trusted_binary: Mapping[str, Any] | None = None,
    approved_linux_cli: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Perform a complete read-only CLI/account compatibility check.

    This helper intentionally has no consume path. With ``codex_path`` omitted,
    discovery also requires exactly one native executable in the global npm
    installation.
    """
    home = (codex_home or _default_codex_home()).expanduser().resolve()
    if _is_linux() and (approved_linux_cli is not None or trusted_binary is not None):
        observed = observe_cli_pin(codex_path)
        exe = Path(observed["path"])
        package_version_before = observed["packageVersion"]
        if trusted_binary is not None:
            # An explicit pin is mandatory, not a cache hint.
            before = _validated_linux_observation(observed, trusted_binary)
        elif (approved_linux_cli is not None
              and exe == Path(approved_linux_cli["codexExe"]).expanduser().resolve()
              and observed["version"] == approved_linux_cli["codexVersion"]
              and observed["sha256"] == approved_linux_cli["codexSha256"]):
            before = _validated_linux_observation(observed, approved_linux_cli)
        else:
            before = _binary_info(exe)  # Changed pin: full provenance audit.
    else:
        exe = _find_native_codex(codex_path)
        package_version_before = _npm_package_version_for_native(exe)
        before = _binary_info(exe)
    _stable_codex_version(before.version)
    if before.version != f"codex-cli {package_version_before}":
        raise GuardError("Codex npm package and native binary versions differ")
    _validate_cli_schema(exe)
    with AppServerTransport(exe, home) as transport:
        account = _read_account(transport)
        identity = _account_identity(account)
        if expected_account_email_sha256 is not None:
            if re.fullmatch(r"[0-9a-f]{64}", expected_account_email_sha256) is None:
                raise GuardError("expected account hash is invalid")
            validate_account_pin(account, expected_account_email_sha256)
        rates = _read_rate_limits(transport)
        rows = _safe_compatibility_rows(rates)
    if _is_linux():
        after_observed = observe_cli_pin(str(exe))
        package_version_after = after_observed["packageVersion"]
        after = BinaryInfo(
            path=after_observed["path"],
            version=after_observed["version"],
            sha256=after_observed["sha256"],
            signer_subject=before.signer_subject,
        )
    else:
        after = _binary_info(exe)
        package_version_after = _npm_package_version_for_native(exe)
    _stable_codex_version(after.version)
    if package_version_after != package_version_before:
        raise GuardError("Codex npm package version changed during validation")
    if after.version != f"codex-cli {package_version_after}":
        raise GuardError("Codex npm package and native binary versions differ")
    validate_binary_pin(
        {"path": before.path, "version": before.version, "sha256": before.sha256},
        {"path": after.path, "version": after.version, "sha256": after.sha256},
    )
    if before.signer_subject != after.signer_subject:
        raise GuardError("Codex executable signature changed during validation")
    return {
        "compatible": True,
        "binary": {
            "path": after.path,
            "version": after.version,
            "sha256": after.sha256,
            "signerSubject": after.signer_subject,
        },
        "accountEmailSha256": identity.email_sha256,
        "availableCount": len(rows),
        "credits": rows,
    }


def _new_transport(exe: Path, codex_home: Path) -> AppServerTransport:
    return AppServerTransport(exe, codex_home)


def _systemd_unit_names(task_name: str) -> tuple[str, str]:
    if not isinstance(task_name, str) or SYSTEMD_CONSUME_TIMER_RE.fullmatch(task_name) is None:
        raise GuardError("systemd consume timer name is invalid")
    return task_name, task_name[: -len(".timer")] + ".service"


def _systemd_user_unit_directory() -> Path:
    # The installer intentionally pins the systemd user-unit search path
    # instead of allowing ambient XDG_CONFIG_HOME to redirect live validation.
    return Path.home().resolve() / ".config" / "systemd" / "user"


def _secure_systemd_unit_directory(path: Path) -> None:
    if path.is_symlink() or not path.is_dir():
        raise GuardError(
            "systemd user unit directory is missing or is a symbolic link"
        )
    metadata = path.stat()
    getuid = getattr(os, "getuid", None)
    if not callable(getuid) or metadata.st_uid != getuid():
        raise GuardError("systemd user unit directory has an unexpected owner")
    if metadata.st_mode & 0o022:
        raise GuardError("systemd user unit directory is group- or world-writable")


def _systemd_on_calendar(trigger_at_utc: str) -> str:
    epoch = _parse_iso_utc(trigger_at_utc)
    return datetime.fromtimestamp(epoch, UTC).strftime("%Y-%m-%d %H:%M:%S UTC")


def _systemd_utc_timestamp(epoch_seconds: int) -> str:
    """Render a time the way systemctl prints it under LC_ALL=C and TZ=UTC."""
    return datetime.fromtimestamp(epoch_seconds, UTC).strftime(
        "%a %Y-%m-%d %H:%M:%S UTC"
    )


def _parse_systemd_utc_timestamp(value: str) -> int:
    try:
        parsed = datetime.strptime(value, "%a %Y-%m-%d %H:%M:%S UTC")
    except ValueError as error:
        raise GuardError("systemd timestamp is invalid") from error
    epoch = int(parsed.replace(tzinfo=UTC).timestamp())
    # strptime accepts a wrong weekday and unpadded fields.
    if _systemd_utc_timestamp(epoch) != value:
        raise GuardError("systemd timestamp is invalid")
    return epoch


def _systemctl_user(
    arguments: Sequence[str], *, timeout: float = 20.0
) -> subprocess.CompletedProcess[str]:
    _assert_supported_linux_host()
    systemctl = shutil.which("systemctl")
    if not systemctl:
        raise GuardError("systemctl is required for Linux scheduled jobs")
    env = os.environ.copy()
    env.update(
        {"LC_ALL": "C", "TZ": "UTC", "SYSTEMD_COLORS": "0", "SYSTEMD_PAGER": "cat"}
    )
    try:
        return subprocess.run(
            [systemctl, "--user", *arguments],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="strict",
            timeout=timeout,
            check=False,
            env=env,
            creationflags=_subprocess_creationflags(),
        )
    except subprocess.TimeoutExpired as error:
        if error.stdout or error.stderr:
            raise GuardError("systemd user-manager response was incomplete") from error
        raise SystemdQueryTimeoutError("systemd user-manager command timed out") from error
    except (OSError, UnicodeError) as error:
        raise GuardError("systemd user-manager command failed") from error


def _systemd_query(arguments: Sequence[str]) -> str:
    """Only classify exact C-locale diagnostics from read-only --user commands."""
    if not arguments or arguments[0] not in {"list-unit-files", "list-units", "show"}:
        raise GuardError("unsupported systemd query")
    completed = _systemctl_user(arguments)
    if (completed.returncode == 1 and completed.stdout == ""
            and re.fullmatch(
                r"Failed to connect to (?:bus|user scope bus via local transport): "
                r"(?:Connection refused|Connection reset by peer|Connection timed out)\n?",
                completed.stderr,
            )):
        raise SystemdBusUnavailableError("systemd user bus connection failed")
    if completed.returncode != 0 or completed.stderr:
        raise GuardError("systemd user-manager query failed")
    return completed.stdout


def _systemd_properties(output: str, properties: set[str]) -> dict[str, str]:
    result: dict[str, str] = {}
    for line in output.splitlines():
        key, sep, value = line.partition("=")
        if not sep or key in result:
            raise GuardError("systemd user unit properties are ambiguous")
        result[key] = value
    if set(result) != properties:
        raise GuardError("systemd user unit properties are incomplete")
    return result


def _systemd_show(unit_name: str, properties: set[str]) -> dict[str, str]:
    output = _systemd_query(
        [
            "show",
            unit_name,
            "--no-pager",
            *(f"--property={name}" for name in sorted(properties)),
        ]
    )
    return _systemd_properties(output, properties)


def _validate_sole_live_timer(task_name: str) -> None:
    """After a manager bus outage, prove this is the only enabled and active timer."""
    options = ["--type=timer", "--no-legend", "--no-pager", "--plain", "--full",
               "codex-reset-consume-*.timer"]
    for command in (["list-unit-files"], ["list-units", "--all"]):
        files = command[0] == "list-unit-files"
        seen: set[str] = set()
        for line in _systemd_query([*command, *options]).splitlines():
            fields = line.split()
            if (len(fields) < (2 if files else 4) or fields[0] in seen
                    or not SYSTEMD_CONSUME_TIMER_RE.fullmatch(fields[0])):
                raise GuardError("invalid systemd consume timer inventory")
            name = fields[0]
            seen.add(name)
            if files:
                valid = fields[1] == ("enabled" if name == task_name else "disabled")
            else:
                allowed = {"active"} if name == task_name else {"inactive", "failed"}
                valid = fields[1] == "loaded" and fields[2] in allowed
            if not valid:
                raise GuardError("systemd consume timer inventory changed")
        if task_name not in seen:
            raise GuardError("systemd consume timer is missing")


def _secure_systemd_unit_file(path: Path) -> None:
    if path.is_symlink() or not path.is_file():
        raise GuardError("systemd user unit file is missing or is a symbolic link")
    metadata = path.stat()
    getuid = getattr(os, "getuid", None)
    if not callable(getuid) or metadata.st_uid != getuid():
        raise GuardError("systemd user unit file has an unexpected owner")
    if metadata.st_mode & 0o022:
        raise GuardError("systemd user unit file is group- or world-writable")


def _parse_systemd_unit_file(path: Path) -> dict[str, dict[str, str]]:
    _secure_systemd_unit_file(path)
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError) as error:
        raise GuardError("systemd user unit file could not be read") from error
    sections: dict[str, dict[str, str]] = {}
    current: dict[str, str] | None = None
    for raw_line in lines:
        line = raw_line.strip()
        if not line or line.startswith(("#", ";")):
            continue
        if line.startswith("[") and line.endswith("]"):
            name = line[1:-1]
            if not name or name in sections:
                raise GuardError("systemd user unit sections are ambiguous")
            current = {}
            sections[name] = current
            continue
        if current is None or "=" not in line:
            raise GuardError("systemd user unit syntax changed")
        key, value = line.split("=", 1)
        if not key or not value or key in current:
            raise GuardError("systemd user unit directives are invalid or duplicated")
        current[key] = value
    return sections


def _single_systemd_word(value: str, label: str) -> str:
    try:
        words = shlex.split(value, posix=True)
    except ValueError as error:
        raise GuardError(f"systemd {label} quoting is invalid") from error
    if len(words) != 1:
        raise GuardError(f"systemd {label} changed")
    return _decode_systemd_literal_percent(words[0], label)


def _decode_systemd_literal_percent(value: str, label: str) -> str:
    decoded: list[str] = []
    index = 0
    while index < len(value):
        if value[index] != "%":
            decoded.append(value[index])
            index += 1
            continue
        if index + 1 >= len(value) or value[index + 1] != "%":
            raise GuardError(f"systemd {label} contains an unapproved percent specifier")
        decoded.append("%")
        index += 2
    return "".join(decoded)


def _validate_linux_unit_loaded(
    unit_name: str,
    expected_path: Path,
    *,
    require_enabled_active: bool,
    extra_properties: set[str] | None = None,
) -> dict[str, str]:
    requested = {
        "LoadState",
        "ActiveState",
        "UnitFileState",
        "FragmentPath",
        "DropInPaths",
        "NeedDaemonReload",
    }
    requested.update(extra_properties or set())
    properties = _systemd_show(
        unit_name,
        requested,
    )
    if properties["LoadState"] != "loaded":
        raise GuardError("systemd user unit is not loaded")
    fragment = Path(properties["FragmentPath"]).expanduser()
    if not fragment.is_absolute() or fragment.resolve() != expected_path.resolve():
        raise GuardError("systemd user unit fragment path changed")
    if properties["DropInPaths"].strip():
        raise GuardError("systemd user unit has an unapproved drop-in")
    if properties["NeedDaemonReload"] != "no":
        raise GuardError("systemd user-manager has not loaded the current unit file")
    if require_enabled_active and (
        properties["UnitFileState"] != "enabled"
        or properties["ActiveState"] != "active"
    ):
        raise GuardError("systemd consume timer is not enabled and active")
    return properties


def _validate_restarted_timer_stamp(
    timer_name: str, manifest: Mapping[str, Any]
) -> None:
    """Accept a past LastTriggerUSec only as the stamp of an unfired timer.

    With Persistent=true, systemd creates the stamp file on the first start.
    Every later start, such as the next login, loads its time as
    LastTriggerUSec even though the service never ran. A real trigger also
    sets LastTriggerUSecMonotonic and moves the stamp to the scheduled time or
    later, which leaves this one-shot calendar without a next elapse.
    """
    trigger = _parse_iso_utc(manifest["schedule"]["triggerAtUtc"])
    created = _parse_iso_utc(manifest.get("createdAtUtc"))
    # One new read keeps every value below from the same moment.
    timer = _systemd_show(
        timer_name,
        {
            "SubState",
            "LastTriggerUSec",
            "LastTriggerUSecMonotonic",
            "NextElapseUSecRealtime",
            "NextElapseUSecMonotonic",
        },
    )
    stamp = _parse_systemd_utc_timestamp(timer["LastTriggerUSec"])
    now = time.time()
    if (
        timer["SubState"] in {"running", "elapsed"}
        and created <= trigger <= stamp <= now
        and not timer["NextElapseUSecRealtime"]
        and timer["NextElapseUSecMonotonic"] == "infinity"
        and timer["LastTriggerUSecMonotonic"] not in {"", "0", "infinity"}
    ):
        raise _SystemdTimerAdvanced("systemd consume timer schedule state changed")
    if (
        timer["SubState"] != "waiting"
        or timer["LastTriggerUSecMonotonic"] != "0"
        or timer["NextElapseUSecMonotonic"] != "0"
        or timer["NextElapseUSecRealtime"] != _systemd_utc_timestamp(trigger)
        or not created <= stamp <= now
        or stamp >= trigger
        or now >= trigger + SYSTEMD_TRIGGER_SETTLE_SECONDS
    ):
        raise GuardError("systemd consume timer schedule state changed")
    if now >= trigger:
        raise SystemdTriggerInProgressError(
            "systemd consume timer is due and has not fired yet"
        )


def _validate_linux_task_exists(task_name: str) -> None:
    timer_name, service_name = _systemd_unit_names(task_name)
    unit_directory = _systemd_user_unit_directory()
    _secure_systemd_unit_directory(unit_directory)
    timer_path = unit_directory / timer_name
    service_path = unit_directory / service_name
    _secure_systemd_unit_file(timer_path)
    _secure_systemd_unit_file(service_path)
    _validate_linux_unit_loaded(timer_name, timer_path, require_enabled_active=False)
    _validate_linux_unit_loaded(service_name, service_path, require_enabled_active=False)


def _disable_task_best_effort(task_name: str | None) -> bool:
    if not task_name:
        return False
    if _is_linux():
        try:
            timer_name, _service_name = _systemd_unit_names(task_name)
            completed = _systemctl_user(["disable", "--now", timer_name])
        except GuardError:
            return False
        return completed.returncode == 0
    if os.name != "nt":
        return False
    completed = subprocess.run(
        ["schtasks", "/Change", "/TN", task_name, "/Disable"],
        capture_output=True,
        text=True,
        errors="replace",
        timeout=20,
        check=False,
        creationflags=_subprocess_creationflags(),
    )
    return completed.returncode == 0


def _delete_task_best_effort(task_name: str | None) -> bool:
    if not task_name:
        return False
    if _is_linux():
        try:
            timer_name, service_name = _systemd_unit_names(task_name)
            if not _disable_task_best_effort(timer_name):
                return False
            unit_directory = _systemd_user_unit_directory()
            _secure_systemd_unit_directory(unit_directory)
            removed = False
            for unit_name in (timer_name, service_name):
                path = unit_directory / unit_name
                try:
                    path.unlink()
                    removed = True
                except FileNotFoundError:
                    continue
                except OSError:
                    return False
            reloaded = _systemctl_user(["daemon-reload"])
            return removed and reloaded.returncode == 0
        except GuardError:
            return False
    if os.name != "nt":
        return False
    completed = subprocess.run(
        ["schtasks", "/Delete", "/TN", task_name, "/F"],
        capture_output=True,
        text=True,
        errors="replace",
        timeout=20,
        check=False,
        creationflags=_subprocess_creationflags(),
    )
    return completed.returncode == 0


def _validate_task_exists(task_name: str) -> None:
    if _is_linux():
        _validate_linux_task_exists(task_name)
        return
    if os.name != "nt":
        raise GuardError("Scheduled Tasks require Windows")
    completed = subprocess.run(
        ["schtasks", "/Query", "/TN", task_name],
        capture_output=True,
        text=True,
        errors="replace",
        timeout=20,
        check=False,
        creationflags=_subprocess_creationflags(),
    )
    if completed.returncode != 0:
        raise GuardError("the one-shot Scheduled Task was not found")


def _xml_local_name(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


def _xml_one(parent: ET.Element, name: str) -> ET.Element:
    matches = [child for child in list(parent) if _xml_local_name(child.tag) == name]
    if len(matches) != 1:
        raise GuardError(f"Scheduled Task XML must contain exactly one {name}")
    return matches[0]


def _xml_text(parent: ET.Element, name: str) -> str:
    node = _xml_one(parent, name)
    if node.text is None or not node.text.strip():
        raise GuardError(f"Scheduled Task XML {name} is empty")
    return node.text.strip()


def _xml_optional_text(parent: ET.Element, name: str) -> str | None:
    matches = [child for child in list(parent) if _xml_local_name(child.tag) == name]
    if len(matches) > 1:
        raise GuardError(f"Scheduled Task XML contains multiple {name} elements")
    if not matches:
        return None
    if matches[0].text is None or not matches[0].text.strip():
        raise GuardError(f"Scheduled Task XML {name} is empty")
    return matches[0].text.strip()


def _parse_task_boundary(value: str) -> int:
    if not isinstance(value, str) or not re.search(r"(?:Z|[+-]\d{2}:\d{2})$", value):
        raise GuardError("Scheduled Task boundary has no explicit UTC offset")
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError as error:
        raise GuardError("Scheduled Task boundary is invalid") from error
    if parsed.tzinfo is None:
        raise GuardError("Scheduled Task boundary has no timezone")
    return int(parsed.astimezone(UTC).timestamp())


# setup keeps terminal service files when it switches the runtimeGuard pin.
# LF and CRLF copies. Read these only as evidence, never import or execute them.
_RETIRED_GUARD_DIGESTS = {
    # beta.9 (4be20ab2)
    "117bacff3a848f72bb47b07b425e46e2b0034a5a4b9b8b9bb6c4bbe9d42b7d6c",
    "748baa5603498bd6fb8b6f1d75361ae2e84c28a729f6a525b3855687bc88c2d7",
    # beta.10 (17bd248)
    "b8afc1b9efccb53a356ca58719c550c2a20f16b4bfbd79f97ab8e21f3f50420e",
    "c109cb73dd4f1d3550b08947b6a7a3528650cc1178cf123b8a89ecee2106c6ad",
    # beta.11 (920c9893)
    "5b671a91af04c1cbcf3fd72239ee8e8fb9551176a12547f54fb87d8aa74d151e",
    "172cae60fb3aae6ab94826800b9a57648d16ad918927e6f581c865c556645abe",
    # beta.12 (da5a38b)
    "56fbba90a5802f56db7f3cc3f791090a9200e0b79260778ed379fbf141c38e60",
    "b2423abe5dc3f0040b250af001e782376372acfb97acc9122ccb15b2ee00734a",
    # beta.13 (8e603ee)
    "2f463e2e1feedb9112c54704e60a7a68368c5022cda325c27eb88ed67ceeaee6",
    "20f99506bbff774e14cbfedee7b1d4b4068fa7c68b6fef447dcdaf0a97a5a910",
}


def _check_previous_manager_python(root: Path, python: str) -> None:
    """Cross-check both setup outputs before bootstrap replaces either one."""
    unit = _systemd_user_unit_directory() / "codex-reset-manager-sync.service"
    wrapper = Path.home().resolve() / ".local" / "bin" / "codex-reset-manager"
    _secure_systemd_unit_file(unit)
    _validate_safe_linux_path(wrapper.parent, label="manager bin", directory=True)
    _validate_safe_linux_path(wrapper, label="manager wrapper", directory=False)
    loaded = _validate_linux_unit_loaded(
        unit.name, unit, require_enabled_active=False, extra_properties={"Id", "MainPID"}
    )
    if (loaded["Id"] != unit.name or loaded["ActiveState"] not in {"inactive", "failed"}
            or loaded["MainPID"] != "0"):
        raise RetiredPythonError("previous manager is not stopped")
    # ManagerSync has multiple Environment directives. Require the single
    # installer-generated ExecStart and the matching final wrapper command.
    lines = unit.read_text(encoding="utf-8").splitlines()
    commands = [line for line in lines if line.partition("=")[0].strip() == "ExecStart"]
    if (len(commands) != 1 or [line for line in lines if line.startswith("[")] != ["[Unit]", "[Service]"]
            or lines.index(commands[0]) < lines.index("[Service]") or any(line.endswith("\\") for line in lines)):
        raise RetiredPythonError("ambiguous previous manager command")
    words = shlex.split(commands[0].removeprefix("ExecStart="), posix=True)
    if len(words) != 7:
        raise RetiredPythonError("invalid previous manager command")
    manager = Path(_decode_systemd_literal_percent(words[2], "ExecStart"))
    match = re.fullmatch(r"codex_reset_manager-([0-9a-f]{64})\.py", manager.name)
    if not match or manager.parent != root / "runners":
        raise RetiredPythonError("invalid previous manager path")
    _validate_safe_linux_path(manager, label="previous manager", directory=False)
    if _sha256_file(manager) != match[1]:
        raise RetiredPythonError("previous manager content changed")
    expected = [python, "-I", str(manager), "--root", str(root)]
    script = wrapper.read_text(encoding="utf-8").splitlines()
    if (commands[0] != "ExecStart=" + _installed_exec_start([*expected, "sync", "--scheduled"])
            or len(script) != 9 or script[0] != "#!/bin/sh"
            or script[4] != f"if [ ! -x {shlex.quote(python)} ]; then"
            or script[-1] != f'exec {shlex.join(expected)} "$@"'):
        raise RetiredPythonError("previous manager Python does not match")


def _installed_exec_start(words: Sequence[str]) -> str:
    # Exact install_linux._unit_quote spelling, including literal percent signs.
    return " ".join('"' + word.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%") + '"'
                    for word in words)


def _check_retired_python(
    manifest_path: Path, manifest: Mapping[str, Any], command: list[str],
    *, installing: bool, changed: bool,
) -> str | None:
    """Compare a job-specific digest. Never stat, resolve or run the old Python."""
    root = manifest_path.parent.parent
    state = root / "state"
    policy_path = state / "policy.json"
    try:
        _validate_safe_linux_path(state, label="manager state", directory=True)
        _validate_safe_linux_path(policy_path, label="manager policy", directory=False)
        policy = _load_json(policy_path, manifest=False)
        current = policy.get("currentJob")
        if (not isinstance(current, dict) or current.get("jobId") != manifest["jobId"]
                or current.get("manifestPath") != str(manifest_path)
                or policy.get("accountEmailSha256") != manifest["account"]["emailSha256"]):
            raise RetiredPythonError("previous reservation changed")
        if not changed and "retiredPythonSha256" not in current:
            return None
        python = Path(command[0])
        job = uuid.UUID(manifest["jobId"]).hex
        suffix = f"{manifest['target']['creditIdSha256'][:12]}-{job[:8]}"
        if (manifest_path != root / "manifests" / f"managed-{job}.json"
                or manifest["task"]["name"] != f"codex-reset-consume-{suffix}.timer"
                or Path(command[2]).parent != root / "runners"
                or not python.is_absolute() or str(python) != command[0] or ".." in python.parts
                or command[0].startswith("//") or not command[0].isprintable() or "$" in command[0]
                or not re.fullmatch(r"python(?:3(?:\.(?:1[1-9]|[2-9][0-9]))?)?", python.name)):
            raise RetiredPythonError("invalid retired Python binding")
        data = json.dumps([manifest, command], sort_keys=True, separators=(",", ":")).encode()
        digest = hashlib.sha256(data).hexdigest()
        if "retiredPythonSha256" in current:
            if current["retiredPythonSha256"] != digest:
                raise RetiredPythonError("retired Python record changed")
        elif installing:
            _check_previous_manager_python(root, command[0])
        else:
            raise RetiredPythonError("missing retired Python record")
        return digest
    except (SystemdBusUnavailableError, SystemdQueryTimeoutError):
        raise
    except (GuardError, OSError, ValueError) as error:
        raise RetiredPythonError("unverified retired Python") from error


def _validate_systemd_task_files(
    task_name: str,
    manifest_path: Path,
    manifest: Mapping[str, Any],
    *,
    retired: bool = False,
    installing: bool = False,
) -> tuple[Path, Path, str | None]:
    timer_name, service_name = _systemd_unit_names(task_name)
    unit_directory = _systemd_user_unit_directory()
    _secure_systemd_unit_directory(unit_directory)
    timer_path = unit_directory / timer_name
    service_path = unit_directory / service_name
    timer = _parse_systemd_unit_file(timer_path)
    service = _parse_systemd_unit_file(service_path)
    if set(timer) != {"Unit", "Timer", "Install"} or set(service) != {"Unit", "Service"}:
        raise GuardError("systemd consume unit sections changed")
    if set(timer["Unit"]) != {"Description"} or not timer["Unit"]["Description"].strip():
        raise GuardError("systemd consume timer Unit section changed")
    if (
        set(service["Unit"]) != {"Description", "RefuseManualStart"}
        or not service["Unit"]["Description"].strip()
        or service["Unit"]["RefuseManualStart"] != "yes"
    ):
        raise GuardError("systemd consume service Unit section changed")
    expected_timer = {
        "OnCalendar": _systemd_on_calendar(manifest["schedule"]["triggerAtUtc"]),
        "Persistent": "true",
        "RemainAfterElapse": "true",
        "AccuracySec": "1s",
        "RandomizedDelaySec": "0",
        "WakeSystem": "false",
        "Unit": service_name,
    }
    if timer["Timer"] != expected_timer or timer["Install"] != {"WantedBy": "timers.target"}:
        raise GuardError("systemd consume timer contract changed")
    expected_service_keys = {
        "Type",
        "ExecStart",
        "WorkingDirectory",
        "Environment",
        "Restart",
        "TimeoutStartSec",
        "UMask",
        "NoNewPrivileges",
    }
    service_directives = service["Service"]
    if set(service_directives) != expected_service_keys:
        raise GuardError("systemd consume service directives changed")
    try:
        actual_command = shlex.split(service_directives["ExecStart"], posix=True)
    except ValueError as error:
        raise GuardError("systemd consume service command quoting is invalid") from error
    actual_command = [
        _decode_systemd_literal_percent(part, "ExecStart")
        for part in actual_command
    ]
    runner = Path(__file__).resolve()
    if retired and len(actual_command) == 7 and actual_command[2] != str(runner):
        archived = Path(actual_command[2])
        if (runner.parent != manifest_path.parent.parent / "runners"
                or archived.parent != runner.parent
                or archived.name not in {f"codex_reset_guard-{digest}.py" for digest in _RETIRED_GUARD_DIGESTS}):
            raise GuardError("systemd retired guard path changed")
        _validate_safe_linux_path(archived, label="retired guard", directory=False)
        if _sha256_file(archived) != archived.stem.rsplit("-", 1)[1]:
            raise GuardError("systemd retired guard content changed")
        runner = archived
    expected_command = [
        str(Path(sys.executable).resolve()),
        "-I",
        str(runner),
        "run",
        "--manifest",
        str(manifest_path.resolve()),
        "--live",
    ]
    changed = actual_command != expected_command
    if changed and (not retired or len(actual_command) != 7 or actual_command[1:] != expected_command[1:]):
        raise GuardError("systemd consume service command changed")
    digest = None
    if retired and (changed or manifest_path.name.startswith("managed-")):
        _validate_failed_reservation(task_name, manifest)
        digest = _check_retired_python(manifest_path, manifest, actual_command, installing=installing, changed=changed)
        if digest and service_directives["ExecStart"] != _installed_exec_start(actual_command):
            raise GuardError("systemd consume service command changed")
    expected_working_directory = str(runner.parent.parent.resolve())
    if service_directives["WorkingDirectory"] != expected_working_directory:
        raise GuardError("systemd consume service working directory changed")
    if (
        _single_systemd_word(
            service_directives["Environment"], "Environment"
        )
        != f"PATH={LINUX_LIVE_SYSTEM_PATH}"
    ):
        raise GuardError("systemd consume service environment changed")
    expected_service = {
        "Type": "oneshot",
        "Restart": "no",
        "TimeoutStartSec": "10min",
        "UMask": "0077",
        "NoNewPrivileges": "yes",
    }
    for key, expected in expected_service.items():
        if service_directives[key] != expected:
            raise GuardError(f"systemd consume service {key} changed")
    return timer_path, service_path, digest


def _validate_failed_reservation(task_name: str, manifest: Mapping[str, Any]) -> None:
    _validate_manifest(manifest)
    execution = manifest.get("execution", {})
    if (manifest["schemaVersion"] != 2 or manifest["armed"] or manifest["state"] != "FAILED"
            or execution["phase"] != "preDispatch"
            or execution["failureCode"] not in {
                FAILURE_PRE_DISPATCH_CLI, FAILURE_PRE_DISPATCH_TASK,
                FAILURE_PRE_DISPATCH_INVENTORY, FAILURE_PRE_DISPATCH_ACCOUNT,
            }
            or manifest["task"]["name"] != task_name):
        raise GuardError("invalid failed reservation")


def _require_stopped_linux_units(timer: Path, service: Path) -> None:
    for path in (timer, service):
        properties = _validate_linux_unit_loaded(
            path.name, path, require_enabled_active=False,
            extra_properties={"Id"} if path == timer else {"Id", "MainPID"},
        )
        if (properties["Id"] != path.name or properties["ActiveState"] not in {"inactive", "failed"}
                or properties["UnitFileState"] != ("disabled" if path == timer else "static")
                or (path == service and properties["MainPID"] != "0")):
            raise GuardError("systemd consume job is not retired")


def _validate_retired_systemd_task_contract(
    task_name: str, manifest_path: Path, manifest: Mapping[str, Any], *, installing: bool = False
) -> str | None:
    """Recheck both unit files and their loaded state without rearming the timer."""
    _validate_failed_reservation(task_name, manifest)
    timer, service, digest = _validate_systemd_task_files(
        task_name, manifest_path, manifest, retired=True, installing=installing
    )
    _require_stopped_linux_units(timer, service)
    # Disabling a timer does not stop a service it has already started.
    output = _systemd_query([
        "list-units", "--all", "--type=service", "--no-legend", "--no-pager",
        "--plain", "--full", "codex-reset-consume-*.service",
    ])
    for line in output.splitlines():
        fields = line.split()
        if (len(fields) < 4 or not fields[0].endswith(".service")
                or not SYSTEMD_CONSUME_TIMER_RE.fullmatch(fields[0].removesuffix(".service") + ".timer")
                or fields[1] != "loaded" or fields[2] not in {"inactive", "failed"}):
            raise GuardError("unexpected systemd consume service")
    # Setup commits the evidence together with the new runtime pins.
    return digest


def _read_systemd_task_state(
    task_name: str,
    manifest_path: Path,
    manifest: Mapping[str, Any],
    *,
    live: bool = False,
) -> tuple[dict[str, str], dict[str, str]]:
    """Check both unit files and the loaded units on every read."""
    timer_path, service_path, _ = _validate_systemd_task_files(task_name, manifest_path, manifest)
    timer_name, service_name = timer_path.name, service_path.name
    timer_properties = _validate_linux_unit_loaded(
        timer_name,
        timer_path,
        # A concurrent pause can disable the timer without stopping this PID.
        # Still check both loaded units and the live service identity below.
        require_enabled_active=not live,
        extra_properties={
            "SubState",
            "LastTriggerUSec",
            "NextElapseUSecRealtime",
            "NextElapseUSecMonotonic",
        },
    )
    service_properties = _validate_linux_unit_loaded(
        service_name,
        service_path,
        require_enabled_active=False,
        extra_properties={"MainPID", "InvocationID"},
    )
    if service_properties["UnitFileState"] != "static":
        raise GuardError("systemd consume service state changed")
    timer_sub_state = timer_properties["SubState"]
    if live and (timer_properties["UnitFileState"], timer_properties["ActiveState"]) != (
        "enabled", "active"
    ):
        if (timer_properties["UnitFileState"] == "disabled"
                and timer_properties["ActiveState"] == "inactive" and timer_sub_state == "dead"
                and not timer_properties["NextElapseUSecRealtime"].strip()
                and timer_properties["NextElapseUSecMonotonic"].strip() in {"0", "infinity"}):
            return timer_properties, service_properties
        raise GuardError("systemd consume timer is not enabled and active")
    last_trigger = timer_properties["LastTriggerUSec"].strip()
    next_realtime = timer_properties["NextElapseUSecRealtime"].strip()
    next_monotonic = timer_properties["NextElapseUSecMonotonic"].strip()
    if timer_sub_state == "waiting":
        # A past last_trigger is checked with the manifest phase below.
        if not next_realtime or next_monotonic != "0":
            raise GuardError("systemd consume timer schedule state changed")
    elif timer_sub_state in {"running", "elapsed"}:
        if not last_trigger or next_realtime or next_monotonic != "infinity":
            raise GuardError("systemd consume timer elapsed state changed")
    else:
        raise GuardError("systemd consume timer substate changed")
    if timer_properties["UnitFileState"] != "enabled":
        raise GuardError("systemd consume timer enablement changed")
    return timer_properties, service_properties


def _validate_systemd_task_contract(
    task_name: str,
    manifest_path: Path,
    manifest: Mapping[str, Any],
    *,
    require_live_identity: bool,
) -> None:
    timer, service = _read_systemd_task_state(
        task_name, manifest_path, manifest, live=require_live_identity
    )
    armed = manifest.get("state") == "ARMED" and manifest.get("armed") is True
    if require_live_identity:
        if not armed:
            raise GuardError("systemd live validation requires an armed manifest")
        if (
            service["ActiveState"] not in {"activating", "active"}
            or service["MainPID"] != str(os.getpid())
            or re.fullmatch(r"[0-9a-f]{32}", service["InvocationID"]) is None
        ):
            raise GuardError("systemd live consume service identity changed")
        if timer["SubState"] == "dead":
            # Only a paused, unblocked policy still bound to this account and
            # job, plus its matching marker, can raise _ConsumeCancelled here.
            _check_manager_binding(manifest_path, manifest, committed=True)
            raise GuardError("systemd consume timer is not enabled and active")
        if timer["SubState"] != "running":
            raise GuardError("systemd live consume timer is not running")
        return
    if not armed and (manifest.get("state") != "UNARMED" or manifest.get("armed") is not False):
        raise GuardError("systemd consume task was validated in an invalid manifest phase")

    if timer["SubState"] == "waiting":
        if service["ActiveState"] == "inactive" and service["MainPID"] == "0":
            if not timer["LastTriggerUSec"].strip():
                return
            if not armed:
                raise GuardError("systemd consume timer schedule state changed")
            try:
                _validate_restarted_timer_stamp(task_name, manifest)
                return
            except _SystemdTimerAdvanced:
                pass
        elif not armed or service["ActiveState"] not in {"activating", "active"}:
            raise GuardError("systemd pre-arm consume service is already running")

        # The timer can fire between systemctl calls. Re-read both units
        # once for an armed job and require the one-shot timer to advance.
        timer, service = _read_systemd_task_state(task_name, manifest_path, manifest)
        if timer["SubState"] == "waiting":
            raise GuardError("systemd consume timer is waiting but service is already running")

    if not armed:
        raise GuardError("systemd unarmed consume timer has already triggered")
    if service["ActiveState"] in {"activating", "active"}:
        raise SystemdTriggerInProgressError("systemd consume service is already running")
    if service["ActiveState"] not in {"inactive", "failed"} or service["MainPID"] != "0":
        raise GuardError("systemd triggered consume service state changed")
    trigger = _parse_iso_utc(manifest["schedule"]["triggerAtUtc"])
    if time.time() < trigger + SYSTEMD_TRIGGER_SETTLE_SECONDS:
        raise SystemdTriggerInProgressError("systemd consume timer trigger is still settling")
    raise SystemdTriggerElapsedError("systemd consume timer elapsed without a terminal result")


def _validate_scheduled_task_contract(
    task_name: str,
    manifest_path: Path,
    manifest: Mapping[str, Any],
    *,
    require_live_identity: bool = False,
) -> None:
    """Revalidate the installed one-shot task immediately before live work."""
    if _is_linux():
        _validate_systemd_task_contract(
            task_name,
            manifest_path,
            manifest,
            require_live_identity=require_live_identity,
        )
        return
    if os.name != "nt":
        raise GuardError("Scheduled Tasks require Windows")
    completed = subprocess.run(
        ["schtasks", "/Query", "/TN", task_name, "/XML"],
        capture_output=True,
        text=True,
        errors="replace",
        timeout=20,
        check=False,
        creationflags=_subprocess_creationflags(),
    )
    if completed.returncode != 0:
        raise GuardError("the one-shot Scheduled Task was not found")
    try:
        root = ET.fromstring(completed.stdout)
    except ET.ParseError as error:
        raise GuardError("Scheduled Task XML could not be parsed") from error
    if _xml_local_name(root.tag) != "Task":
        raise GuardError("Scheduled Task XML root changed")

    actions = _xml_one(root, "Actions")
    action = _xml_one(actions, "Exec")
    runner = Path(__file__).resolve()
    expected_command = Path(sys.executable).resolve()
    actual_command = Path(_xml_text(action, "Command")).resolve()
    if os.path.normcase(str(actual_command)) != os.path.normcase(str(expected_command)):
        raise GuardError("Scheduled Task Python executable changed")
    expected_arguments = (
        f'"{runner}" run --manifest "{manifest_path.resolve()}" --live'
    )
    if _xml_text(action, "Arguments") != expected_arguments:
        raise GuardError("Scheduled Task arguments changed")
    expected_working_directory = runner.parent.parent
    actual_working_directory = Path(
        _xml_text(action, "WorkingDirectory")
    ).resolve()
    if os.path.normcase(str(actual_working_directory)) != os.path.normcase(
        str(expected_working_directory)
    ):
        raise GuardError("Scheduled Task working directory changed")

    triggers = _xml_one(root, "Triggers")
    trigger = _xml_one(triggers, "TimeTrigger")
    start = _parse_task_boundary(_xml_text(trigger, "StartBoundary"))
    end = _parse_task_boundary(_xml_text(trigger, "EndBoundary"))
    if (
        start != _parse_iso_utc(manifest["schedule"]["triggerAtUtc"])
        or end != _parse_iso_utc(manifest["schedule"]["cutoffAtUtc"])
    ):
        raise GuardError("Scheduled Task time boundaries changed")

    principals = _xml_one(root, "Principals")
    principal = _xml_one(principals, "Principal")
    if _xml_text(principal, "LogonType") != "InteractiveToken":
        raise GuardError("Scheduled Task logon type changed")
    run_level = _xml_optional_text(principal, "RunLevel")
    if run_level not in {None, "LeastPrivilege"}:
        raise GuardError("Scheduled Task run level changed")

    settings = _xml_one(root, "Settings")
    required_settings = {
        "WakeToRun": "true",
        "StartWhenAvailable": "true",
        "AllowStartOnDemand": "false",
        "MultipleInstancesPolicy": "IgnoreNew",
        "DisallowStartIfOnBatteries": "false",
        "StopIfGoingOnBatteries": "false",
        "ExecutionTimeLimit": "PT15M" if manifest.get("schemaVersion") == 3 else "PT10M",
    }
    for name, expected in required_settings.items():
        if _xml_text(settings, name) != expected:
            raise GuardError(f"Scheduled Task {name} changed")
    enabled = _xml_optional_text(settings, "Enabled")
    if enabled not in {None, "true"}:
        raise GuardError("Scheduled Task Enabled changed")


def _validate_live_scheduled_task_contract(
    task_name: str, manifest_path: Path, manifest: Mapping[str, Any]
) -> None:
    _validate_scheduled_task_contract(
        task_name,
        manifest_path,
        manifest,
        require_live_identity=True,
    )


def _finish_cancelled(
    manifest_path: Path, manifest: dict[str, Any], *, before_first_write: bool = False,
) -> RunResult:
    _update_manifest_state(
        manifest_path,
        manifest,
        "DISARMED",
        armed=False,
        phase="preDispatch" if before_first_write else None,
        failure_code=FAILURE_USER_CANCELLED,
    )
    _log_event(manifest_path, manifest, "disarmed", reason="cancellation-requested")
    _disable_task_best_effort(manifest["task"]["name"])
    return RunResult("DISARMED", message="cancellation requested")


def _finish_nothing(manifest_path: Path, manifest: dict[str, Any], reason: str) -> RunResult:
    _update_manifest_state(
        manifest_path, manifest, "NO_ACTION", armed=False, phase="postDispatch",
        failure_code=FAILURE_POST_DISPATCH_NOTHING,
    )
    _log_event(manifest_path, manifest, "no-action", reason=reason)
    _disable_task_best_effort(manifest["task"]["name"])
    return RunResult("NO_ACTION", outcome="nothingToReset")


def _finish_cutoff(manifest_path: Path, manifest: dict[str, Any], reason: str) -> RunResult:
    _update_manifest_state(
        manifest_path, manifest, "NO_ACTION", armed=False, phase="preDispatch",
        failure_code=FAILURE_PRE_DISPATCH_CUTOFF,
    )
    _log_event(manifest_path, manifest, "no-action", reason=reason)
    _disable_task_best_effort(manifest["task"]["name"])
    return RunResult("NO_ACTION", message="cutoff reached before dispatch")


def _wait_until(
    epoch_seconds: int,
    *,
    sleeper: Callable[[float], None] = time.sleep,
    now_func: Callable[[], float] = time.time,
    window: _LinuxLiveWindow | None = None,
) -> None:
    while True:
        remaining = epoch_seconds - now_func()
        if remaining <= 0:
            return
        if window is None:
            sleeper(min(remaining, 30.0))
        else:
            if window.cancelled():
                raise _ConsumeCancelled("consume cancelled while waiting")
            budget = window.remaining()
            if budget <= 0:
                raise SafetyCheckError(
                    "time", "system clock moved back during the live window", transient=True
                )
            window.sleep(min(remaining, 1.0, budget))


class _LinuxLiveWindow:
    """Keep one monotonic budget and in-memory key across the whole live run."""

    def __init__(
        self,
        path: Path,
        sleeper: Callable[[float], None],
        now_func: Callable[[], float],
    ) -> None:
        self.path = path
        self.sleeper = sleeper
        self.now_func = now_func
        self.manifest = _load_json(path)
        _validate_manifest(self.manifest)
        schedule = self.manifest["schedule"]
        self.cutoff = _parse_iso_utc(schedule["cutoffAtUtc"])
        self.started = time.monotonic()
        now = now_func()
        self.budget = min(LINUX_PRE_DISPATCH_WAIT_SECONDS, self.cutoff - now)
        # A later reading before the trigger can only be a clock correction.
        self.began_after_trigger = now >= _parse_iso_utc(schedule["triggerAtUtc"])
        self.idempotency_key = str(uuid.uuid4())
        self.slept = 0.0
        self.bus_retries = 0
        self.other_retries = 0
        # Set before the crash-safe record that precedes the first request.
        self.request_possible = False

    def elapsed(self) -> float:
        return max(self.slept, time.monotonic() - self.started)

    def remaining(self, now: float | None = None) -> float:
        elapsed = self.elapsed()
        if now is None:
            now = self.now_func()
        # Once either clock has shortened the window, a later step back
        # cannot reclaim that time.
        self.budget = min(self.budget, elapsed + (self.cutoff - now))
        return self.budget - elapsed

    def wait_for_retry(self, received: float, delay: float) -> bool:
        """A clock correction must neither move a retry nor extend its deadline."""
        if (self.manifest["schemaVersion"] == LEGACY_MANIFEST_SCHEMA_VERSION
                and not self.path.name.startswith("managed-") and self.sleeper is not time.sleep):
            # Preserve the single callback per retry for standalone v1 custom
            # sleepers. The built-in sleeper always polls for cancellation.
            if self.cancelled() or delay >= self.remaining():
                return False
            self.sleep(delay)
            return not self.cancelled() and self.remaining() > 0
        due = received + delay
        while not self.cancelled():
            remaining = self.remaining()
            if remaining <= 0:
                return False
            delay = due - self.elapsed()
            if delay <= 0:
                return True
            if delay >= remaining:
                return False
            self.sleep(min(delay, 1.0))
        return False

    def sleep(self, seconds: float) -> None:
        self.slept += seconds
        self.sleeper(seconds)

    def cancelled(self) -> bool:
        return _cancellation_requested(self.path, self.manifest)

    def first_write_refused(self, manifest: dict[str, Any], error: TransportError) -> RunResult:
        """Only called for a proven local rejection, never for a replay."""
        failure = error.reason if isinstance(error, _ConsumeRefused) else error
        if isinstance(failure, _ConsumeCancelled):
            return _finish_cancelled(self.path, manifest, before_first_write=True)
        disconnected = not isinstance(error, _ConsumeRefused) and _is_transient_pre_dispatch_failure(error)
        time_failure = isinstance(failure, SafetyCheckError) and failure.check == "time"
        if (disconnected or time_failure) and self.remaining() <= 0:
            return _finish_cutoff(self.path, manifest, "cutoff-before-write")
        if disconnected or (time_failure and failure.transient):
            # Only clear the in-memory barrier once the rollback is durable.
            # The outer retry loop will re-read the job and repeat every check.
            _update_manifest_state(self.path, manifest, "ARMED", armed=True, phase="preDispatch")
            self.request_possible = False
        else:
            _update_manifest_state(
                self.path, manifest, "FAILED", armed=False, phase="preDispatch",
                failure_code=_guard_failure_code(failure, post_dispatch=False),
            )
            _disable_task_best_effort(manifest["task"]["name"])
        raise failure

    def log(self, event: str, **fields: Any) -> None:
        _log_event(self.path, self.manifest, event, **fields)

    def read_reservation(self) -> tuple[dict[str, Any], RunResult | None]:
        """Read the manifest again. Only an armed reservation may keep waiting."""
        manifest = _load_json(self.path)
        _validate_manifest(manifest)
        if manifest["jobId"] != self.manifest["jobId"]:
            raise GuardError("manifest was replaced while the live run was waiting")
        if manifest["state"] in {"DISARMED", "CLEANED"}:
            return manifest, RunResult("DISARMED", message="cancellation requested")
        if not manifest["armed"] or manifest["state"] != "ARMED":
            raise GuardError("manifest is not armed for live execution")
        return manifest, None

    def finish_without_lock(self) -> RunResult:
        """End a reservation that never obtained dispatch.lock.

        A guard that runs this same job holds its manifest lock until it exits,
        so this write can never replace the result of a dispatch.
        """
        with ManifestLock(self.path):
            manifest, stopped = self.read_reservation()
            if stopped is not None:
                return stopped
            if _cancellation_requested(self.path, manifest):
                return _finish_cancelled(self.path, manifest)
            _update_manifest_state(
                self.path,
                manifest,
                "NO_ACTION",
                armed=False,
                failure_code=FAILURE_PRE_DISPATCH_CUTOFF,
            )
            _log_event(self.path, manifest, "no-action", reason="dispatch-lock-busy")
            _disable_task_best_effort(manifest["task"]["name"])
            return RunResult(
                "NO_ACTION", message="dispatch lock stayed busy until the deadline"
            )

    def acquire(self, lock: DispatchLock) -> RunResult | None:
        """Wait for dispatch.lock. Return a result when the run ends without it."""
        cancel_polls = 0
        while True:
            try:
                lock.__enter__()
            except DispatchLockBusyError:
                pass
            else:
                if self.slept:
                    self.log("dispatch-lock-acquired", waitedSeconds=round(self.slept, 1))
                return None
            _manifest, stopped = self.read_reservation()
            if stopped is not None:
                return stopped
            if self.cancelled():
                # The requester records DISARMED itself right after its marker.
                # Finish the job here only when that did not happen.
                cancel_polls += 1
                if cancel_polls > DISPATCH_LOCK_CANCEL_POLLS:
                    return self.finish_without_lock()
            remaining = self.remaining()
            if remaining <= 0:
                return self.finish_without_lock()
            if not self.slept:
                self.log("dispatch-lock-wait", remainingSeconds=int(remaining))
            self.sleep(min(DISPATCH_LOCK_POLL_SECONDS, remaining))

    def wait_to_retry(self, error: GuardError) -> bool:
        """Back off after a transient failure. False makes the failure final."""
        if self.request_possible or not _is_transient_pre_dispatch_failure(error):
            return False
        if isinstance(error, SafetyCheckError) and error.check.startswith("task") and self.cancelled():
            # An unanswered systemd query is not evidence of a disabled timer.
            return False
        # Separate backoffs share the original deadline, even across mixed failures.
        if isinstance(error, SafetyCheckError) and error.check == "task-bus":
            attempt = self.bus_retries
            if attempt >= len(SYSTEMD_BUS_RETRY_DELAYS):
                return False
            delay = SYSTEMD_BUS_RETRY_DELAYS[attempt]
            self.bus_retries += 1
        else:
            attempt = self.other_retries
            delay = min(2.0 ** min(attempt, 4), PRE_DISPATCH_RETRY_MAX_SECONDS)
            self.other_retries += 1
        delay = min(delay, self.remaining())
        if delay <= 0:
            return False
        self.log(
            "pre-dispatch-retry",
            attempt=attempt + 1,
            failureCode=_guard_failure_code(error, post_dispatch=False),
            delaySeconds=round(delay, 3),
        )
        while delay > 0 and not self.cancelled():
            step = min(delay, 1.0, self.remaining())
            if step <= 0:
                return False
            self.sleep(step)
            delay -= step
        return self.remaining() > 0

    def disarmed_while_waiting(self) -> RunResult | None:
        if not self.slept or self.request_possible:
            return None
        with contextlib.suppress(GuardError):
            return self.read_reservation()[1]
        return None


def _is_transient_pre_dispatch_failure(error: GuardError) -> bool:
    """Allow a retry only for clock and network failures of read-only checks."""
    if isinstance(error, SafetyCheckError):
        return error.transient
    if isinstance(error, TransportError):
        return not isinstance(error.__cause__, ProtocolError)
    if not isinstance(error, RpcError) or error.method not in READ_RPC_METHODS:
        return False
    fields = _exact_rpc_error(error.error)
    if fields is None:
        return False
    code, message = fields
    return code in TRANSIENT_READ_RPC_CODES and AUTHENTICATION_ERROR_RE.search(message) is None


def _validate_live_context(
    manifest: Mapping[str, Any],
    account_response: Mapping[str, Any],
    rate_response: Mapping[str, Any],
) -> str:
    try:
        validate_account_pin(account_response, manifest["account"]["emailSha256"])
    except GuardError as error:
        raise SafetyCheckError("account", str(error)) from error
    try:
        return resolve_pinned_credit(rate_response, manifest["target"])
    except MissingPinnedCredit as error:
        raise SafetyCheckError("removed", str(error)) from error
    except GuardError as error:
        raise SafetyCheckError("inventory", str(error)) from error


def _guard_failure_code(error: GuardError, *, post_dispatch: bool) -> str:
    # The manager treats transport outages as transient. Preserve a confirmed
    # protocol failure even when it was discovered by the final stdin check.
    if isinstance(error, _BeforeStdinError) and isinstance(error.__cause__, ProtocolError):
        error = error.__cause__
    if isinstance(error, SafetyCheckError):
        codes = {
            ("cli", False): FAILURE_PRE_DISPATCH_CLI,
            ("task", False): FAILURE_PRE_DISPATCH_TASK,
            ("task-query", False): FAILURE_PRE_DISPATCH_TASK_QUERY,
            ("task-bus", False): FAILURE_PRE_DISPATCH_BUS,
            ("time", False): FAILURE_PRE_DISPATCH_TIME,
            ("time", True): FAILURE_POST_DISPATCH_TIME,
            ("account", False): FAILURE_PRE_DISPATCH_ACCOUNT,
            ("account", True): FAILURE_POST_DISPATCH_ACCOUNT,
            ("inventory", False): FAILURE_PRE_DISPATCH_INVENTORY,
            ("inventory", True): FAILURE_POST_DISPATCH_INVENTORY,
            ("removed", False): "REMOVED_BEFORE_DISPATCH",
            ("removed", True): FAILURE_POST_DISPATCH_INVENTORY,
        }
        return codes.get(
            (error.check, post_dispatch),
            FAILURE_POST_DISPATCH_UNCONFIRMED
            if post_dispatch
            else FAILURE_PRE_DISPATCH_GUARD,
        )
    if isinstance(error, TransportError):
        return (
            FAILURE_POST_DISPATCH_TRANSPORT
            if post_dispatch
            else FAILURE_PRE_DISPATCH_TRANSPORT
        )
    if isinstance(error, RpcError):
        return FAILURE_POST_DISPATCH_RPC if post_dispatch else FAILURE_PRE_DISPATCH_RPC
    if isinstance(error, ProtocolError):
        return (
            FAILURE_POST_DISPATCH_PROTOCOL
            if post_dispatch
            else FAILURE_PRE_DISPATCH_PROTOCOL
        )
    return (
        FAILURE_POST_DISPATCH_UNCONFIRMED
        if post_dispatch
        else FAILURE_PRE_DISPATCH_GUARD
    )


def _task_check_error(error: GuardError) -> SafetyCheckError:
    """Only an unanswered systemd query may be repeated. Any other result is final."""
    if isinstance(error, SystemdBusUnavailableError):
        return SafetyCheckError("task-bus", str(error), transient=True)
    timed_out = isinstance(error, SystemdQueryTimeoutError)
    return SafetyCheckError(
        "task-query" if timed_out else "task", str(error), transient=timed_out
    )


def _check_manager_binding(
    path: Path, manifest: Mapping[str, Any], *, committed: bool,
    rates: Mapping[str, Any] | None = None,
) -> None:
    """A child cannot authorize its own live dispatch, even if its parent dies."""
    if not path.name.startswith("managed-") and manifest["schemaVersion"] != 3:
        return
    state = path.parent.parent / "state"
    policy = _load_json(state / "policy.json", manifest=False)
    if rates is not None:
        entries = policy.get("quarantine", [])
        if not isinstance(entries, list):
            raise GuardError("invalid manager quarantine")
        try:
            ids = {row.id_sha256 for row in _credit_records(rates)}
        except GuardError as error:
            # This pass precedes _validate_live_context for managed jobs.
            raise SafetyCheckError("inventory", str(error)) from error
        for entry in entries:
            if (not isinstance(entry, Mapping)
                    or not re.fullmatch(r"[0-9a-f]{64}", str(entry.get("creditIdSha256")))
                    or entry["creditIdSha256"] in ids):
                raise SafetyCheckError("inventory", "manager quarantine conflict")
    job_id = manifest["jobId"]
    if (path.name != f"managed-{uuid.UUID(job_id).hex}.json"
            or policy.get("accountEmailSha256") != manifest["account"]["emailSha256"]):
        raise GuardError("manager account or consent changed")
    if committed and policy.get("currentJob") != {"jobId": job_id, "manifestPath": str(path.resolve())}:
        raise GuardError("manager did not commit this job")
    if policy.get("enabled") is not True:
        if (committed and _is_linux() and policy.get("enabled") is False
                and policy.get("blocked") is None and _cancellation_requested(path, manifest)):
            raise _ConsumeCancelled("manager paused this job")
        raise GuardError("manager account or consent changed")
    if committed:
        block = policy.get("blocked")
        accepted = {"TIME_NOT_SYNCHRONIZED", "CLI_VALIDATION_FAILED", "CLI_PACKAGE_MISMATCH"}
        if _is_linux():
            # The manager got no answer from systemd and kept the reservation.
            # This run still has to verify the timer, service and PID itself.
            accepted.update({"TASK_QUERY_TIMEOUT", "TASK_QUERY_BUS_UNAVAILABLE"})
            if (rates is None and isinstance(block, Mapping)
                    and block.get("code") == "TASK_QUERY_BUS_UNAVAILABLE"):
                _validate_sole_live_timer(manifest["task"]["name"])
        if block is not None and (
            not isinstance(block, Mapping) or block.get("code") not in accepted
        ):
            raise GuardError("manager blocked this job")
        return
    expected = _load_json(state / "enrollment.json", manifest=False)
    approved = policy.get("approvedCli")
    if (policy.get("blocked") is not None or policy.get("currentJob") is not None
            or expected != {"jobId": job_id, "accountEmailSha256": policy["accountEmailSha256"],
                            "target": manifest["target"]}
            or not isinstance(approved, Mapping)
            or any(approved.get(key) != manifest["runtime"][key]
                   for key in ("codexExe", "codexVersion", "codexSha256", "signerSubject"))):
        raise GuardError("enrollment no longer matches manager selection")


def _run_guard_impl(
    manifest_path: Path,
    *,
    live: bool,
    transport_factory: Callable[[Path, Path], AppServerTransport] = _new_transport,
    sleeper: Callable[[float], None] = time.sleep,
    now_func: Callable[[], float] = time.time,
    binary_observer: Callable[[Mapping[str, Any]], Mapping[str, str]] = _observe_pinned_binary,
    time_verifier: Callable[[], str] = _time_status,
    task_verifier: Callable[[str, Path, Mapping[str, Any]], None] = _validate_live_scheduled_task_contract,
    window: _LinuxLiveWindow | None = None,
) -> RunResult:
    manifest_path = manifest_path.resolve()
    with ManifestLock(manifest_path):
        manifest = _load_json(manifest_path)
        _validate_manifest(manifest)
        # v1 persisted a UUIDv4 in the manifest. New v2 jobs keep it only in
        # this live process: all retries reuse it, while a process/PC loss is
        # already crash-safely terminal and must never be resumed.
        if manifest["schemaVersion"] == LEGACY_MANIFEST_SCHEMA_VERSION:
            idempotency_key = str(manifest["idempotencyKey"])
        else:
            idempotency_key = window.idempotency_key if window is not None else str(uuid.uuid4())
        codex_home = Path(manifest["runtime"]["codexHome"])
        exe = Path(manifest["runtime"]["codexExe"])

        def verify_launch() -> tuple[int, ...] | None:
            try:
                stamp = (_linux_binary_stamp(exe)
                         if window is not None and transport_factory is _new_transport else None)
                validate_binary_pin(_manifest_runtime_pin(manifest), binary_observer(manifest))
                return stamp
            except (GuardError, OSError) as error:
                if live:
                    raise SafetyCheckError("cli", str(error)) from error
                raise

        if window is None:
            verify_launch()

        clock = None
        if live:
            if not manifest["armed"] or manifest["state"] != "ARMED":
                if (window is not None and manifest["state"] == "INDETERMINATE"
                        and not manifest["armed"] and manifest.get("execution", {}).get("phase") == "postDispatch"):
                    # A restart has no new information about the previous write.
                    return RunResult("INDETERMINATE", message="prior dispatch did not finish")
                if manifest["state"] in {"DISPATCHING", "INDETERMINATE"}:
                    _update_manifest_state(
                        manifest_path,
                        manifest,
                        "INDETERMINATE",
                        armed=False,
                        phase="postDispatch",
                        failure_code=FAILURE_POST_DISPATCH_UNCONFIRMED,
                    )
                    return RunResult("INDETERMINATE", message="prior dispatch did not finish")
                raise GuardError("manifest is not armed for live execution")
            if _cancellation_requested(manifest_path, manifest):
                return _finish_cancelled(manifest_path, manifest)
            try:
                _check_manager_binding(manifest_path, manifest, committed=True)
                task_verifier(manifest["task"]["name"], manifest_path, manifest)
                if window is not None and window.cancelled():
                    return _finish_cancelled(manifest_path, manifest)
            except _ConsumeCancelled:
                return _finish_cancelled(manifest_path, manifest)
            except GuardError as error:
                raise _task_check_error(error) from error
            local_now = now_func
            clock = VerifiedClock(local_now) if (
                manifest["schemaVersion"] == 3 and time_verifier is _time_status
            ) else None
            wall_baseline = local_now()
            monotonic_baseline = time.monotonic()

            def verify_live_clock() -> None:
                nonlocal wall_baseline, monotonic_baseline
                # After a response, allow a correction only across a fresh,
                # stable synchronization check. Never reset the run budget.
                if window is not None and window.request_possible:
                    wall_baseline = local_now()
                    monotonic_baseline = time.monotonic()
                try:
                    if clock:
                        clock.verify(force=True)
                        return
                    time_verifier()
                except GuardError as error:
                    raise SafetyCheckError(
                        "time", str(error), transient=getattr(error, "transient", False)
                    ) from error
                check_clock_step()

            def check_clock_step(now: float | None = None) -> None:
                if now_func is time.time and sleeper is time.sleep:
                    wall_elapsed = (now_func() if now is None else now) - wall_baseline
                    monotonic_elapsed = time.monotonic() - monotonic_baseline
                    if abs(wall_elapsed - monotonic_elapsed) > 2.0:
                        raise SafetyCheckError(
                            "time",
                            "system clock changed during the live window",
                            transient=True,
                        )

            def verified_now() -> float:
                assert clock is not None
                try:
                    return clock.now()
                except GuardError as error:
                    raise SafetyCheckError("time", str(error)) from error

            verify_live_clock()
            if clock:
                now_func = verified_now
            trigger = _parse_iso_utc(manifest["schedule"]["triggerAtUtc"])
            process_at = _parse_iso_utc(manifest["schedule"]["processAtUtc"])
            cutoff = _parse_iso_utc(manifest["schedule"]["cutoffAtUtc"])
            now = int(now_func())
            # Windows starts the task using the local (uncorrected) clock.
            if local_now() < trigger:
                if window is not None and window.began_after_trigger:
                    raise SafetyCheckError(
                        "time", "system clock moved back before the trigger", transient=True
                    )
                raise GuardError("live execution started before the allowed trigger")
            if now >= cutoff or (window is not None and window.remaining() <= 0):
                return _finish_cutoff(manifest_path, manifest, "cutoff-reached")
        else:
            process_at = _parse_iso_utc(manifest["schedule"]["processAtUtc"])
            cutoff = _parse_iso_utc(manifest["schedule"]["cutoffAtUtc"])

            def verify_live_clock() -> None:
                return None

        if live and clock:
            _wait_until(process_at - 30, sleeper=sleeper, now_func=now_func)
            if _cancellation_requested(manifest_path, manifest):
                return _finish_cancelled(manifest_path, manifest)
            if now_func() >= cutoff:
                _update_manifest_state(manifest_path, manifest, "NO_ACTION", armed=False,
                                       failure_code=FAILURE_PRE_DISPATCH_CUTOFF)
                _disable_task_best_effort(manifest["task"]["name"])
                return RunResult("NO_ACTION", message="cutoff reached after resume")
            # The Windows wait may span a CLI upgrade or a task edit.
            try:
                validate_binary_pin(_manifest_runtime_pin(manifest), binary_observer(manifest))
            except GuardError as error:
                raise SafetyCheckError("cli", str(error)) from error
            try:
                _check_manager_binding(manifest_path, manifest, committed=True)
                task_verifier(manifest["task"]["name"], manifest_path, manifest)
            except GuardError as error:
                raise SafetyCheckError("task", str(error)) from error

        write_started = False

        @contextlib.contextmanager
        def consume_write(rates: Mapping[str, Any]):
            nonlocal write_started
            assert window is not None
            # Called after the transport's local writer lock. The slow clock,
            # account, CLI and systemd probes have already run outside this lock.
            try:
                with _ConsumeWriteLock(manifest_path):
                    _check_manager_binding(manifest_path, manifest, committed=True, rates=rates)
                    if _cancellation_requested(manifest_path, manifest):
                        raise _ConsumeCancelled("consume cancelled before write")
                    # Use one wall sample for the clock step and both bounds.
                    now = now_func()
                    if not math.isfinite(now) or window.remaining(now) <= 0:
                        raise SafetyCheckError("time", "dispatch window closed")
                    check_clock_step(now)
                    if now < process_at:
                        raise SafetyCheckError("time", "dispatch window has not opened", transient=True)
                    write_started = True
                    yield
            except _BeforeStdinError:
                # A generic after_write=False cannot undo entry into the write guard.
                write_started = False
                raise
            except GuardError as error:
                if write_started:
                    raise
                raise _ConsumeRefused(error) from error
            except OSError as error:
                if write_started:
                    raise
                raise _ConsumeRefused(GuardError("cannot verify consume lock or policy")) from error

        launch_stamp = None
        if window is not None:
            # Run the expensive pin check once, after the systemd and time probes.
            launch_stamp = verify_launch()
            if window.cancelled():
                return _finish_cancelled(manifest_path, manifest)
            if window.remaining() <= 0:
                return _finish_cutoff(manifest_path, manifest, "cutoff-before-launch")
        retrying_nothing = False
        transport = transport_factory(exe, codex_home)
        try:
            if launch_stamp is not None:
                transport.linux_launch_stamp = launch_stamp
            if window is not None and window.cancelled():
                return _finish_cancelled(manifest_path, manifest)
            transport.start()
            account = _read_account(transport)
            rate_limits = _read_rate_limits(transport)
            _check_manager_binding(manifest_path, manifest, committed=True, rates=rate_limits)
            raw_credit_id = _validate_live_context(manifest, account, rate_limits)
            if not live:
                _log_event(
                    manifest_path,
                    manifest,
                    "dry-run-ok",
                    targetHashPrefix=manifest["target"]["creditIdSha256"][:12],
                )
                return RunResult("DRY_RUN_OK", message="target and account validated")

            if now_func() < process_at:
                _wait_until(process_at, sleeper=sleeper, now_func=now_func, window=window)

            had_ambiguous = False
            while True:
                if _cancellation_requested(manifest_path, manifest):
                    raise _ConsumeCancelled("consume cancelled")
                if now_func() >= cutoff or (window is not None and window.remaining() <= 0):
                    if window is not None and retrying_nothing:
                        return _finish_nothing(manifest_path, manifest, "retry-cutoff")
                    return _finish_cutoff(manifest_path, manifest, "nothing-to-reset-before-cutoff")

                try:
                    account = _read_account(transport)
                    rate_limits = _read_rate_limits(transport)
                    _check_manager_binding(manifest_path, manifest, committed=True, rates=rate_limits)
                    raw_credit_id = _validate_live_context(manifest, account, rate_limits)
                    verify_live_clock()
                except GuardError as error:
                    if window is None or not retrying_nothing:
                        raise
                    # Even an unanswered read here is not a second consume.
                    # Only the live process knows all prior writes were answered.
                    _log_event(manifest_path, manifest, "retry-check-stopped",
                               failureCode=_guard_failure_code(error, post_dispatch=True))
                    return _finish_nothing(manifest_path, manifest, "retry-check-stopped")
                if now_func() < process_at:
                    if window is not None and retrying_nothing:
                        return _finish_nothing(manifest_path, manifest, "retry-before-window")
                    _wait_until(process_at, sleeper=sleeper, now_func=now_func, window=window)
                    continue
                if _cancellation_requested(manifest_path, manifest):
                    raise _ConsumeCancelled("consume cancelled")
                if now_func() >= cutoff or (window is not None and window.remaining() <= 0):
                    if window is not None and retrying_nothing:
                        return _finish_nothing(manifest_path, manifest, "retry-cutoff")
                    return _finish_cutoff(manifest_path, manifest, "cutoff-after-validation")
                # Persist the crash-safe terminal interpretation before the
                # raw ID leaves this process. A successful response may
                # replace it, but a process/PC loss leaves INDETERMINATE.
                if window is not None:
                    window.request_possible = True
                _update_manifest_state(
                    manifest_path,
                    manifest,
                    "INDETERMINATE",
                    armed=False,
                    phase="postDispatch",
                    failure_code=FAILURE_POST_DISPATCH_UNCONFIRMED,
                )
                consume_result: Mapping[str, Any] | None = None
                indeterminate_reason = "unconfirmed-dispatch"
                indeterminate_failure_code = FAILURE_POST_DISPATCH_UNCONFIRMED
                write_started = False
                try:
                    if window is None and (not process_at <= now_func() < cutoff
                                           or _cancellation_requested(manifest_path, manifest)):
                        raise SafetyCheckError("time", "dispatch window closed")
                    consume_result = _consume_exact(
                        transport, raw_credit_id, idempotency_key,
                        write_guard=consume_write(rate_limits) if window is not None else None,
                    )
                except TransportError as error:
                    if window is not None and error.after_write is False and not write_started:
                        # Only this process knows that the provisional record
                        # did not reach stdin. Never re-arm a previous write.
                        if retrying_nothing:
                            return _finish_nothing(manifest_path, manifest, "retry-refused")
                        return window.first_write_refused(manifest, error)
                    classification = "ambiguous" if error.after_write else "indeterminate"
                    had_ambiguous = error.after_write
                    indeterminate_reason = "transport-error"
                    indeterminate_failure_code = FAILURE_POST_DISPATCH_TRANSPORT
                except RpcError as error:
                    had_ambiguous = _is_ambiguous_consume_timeout(error)
                    classification = "ambiguous" if had_ambiguous else "indeterminate"
                    indeterminate_reason = "rpc-error"
                    indeterminate_failure_code = FAILURE_POST_DISPATCH_RPC
                except ProtocolError:
                    classification = "indeterminate"
                    indeterminate_reason = "response-schema"
                    indeterminate_failure_code = FAILURE_POST_DISPATCH_PROTOCOL
                else:
                    try:
                        classification = classify_consume_result(
                            consume_result, had_ambiguous_transport=had_ambiguous
                        )
                    except GuardError:
                        classification = "indeterminate"
                        indeterminate_reason = "response-contract"
                        indeterminate_failure_code = FAILURE_POST_DISPATCH_RESPONSE

                if classification == "ambiguous":
                    resolved = False
                    for replay_index in range(MAX_AMBIGUOUS_REPLAYS):
                        delay = 2.0 if replay_index == 0 else 4.0
                        if window is not None:
                            received = window.elapsed()
                        action = transport_failure_action(
                            replay_index,
                            have_in_memory_credit_id=bool(raw_credit_id),
                            now=datetime.fromtimestamp(now_func(), UTC),
                            expires_at=datetime.fromtimestamp(
                                manifest["target"]["expiresAt"], UTC
                            ),
                        )
                        if action != "replay":
                            break
                        if window is None:
                            sleeper(delay)
                        elif not window.wait_for_retry(received, delay):
                            break
                        if _is_linux():
                            # Draining the old process may block. Recheck immediately
                            # before launching again, keeping the original loss on failure.
                            try:
                                transport.close()
                                launch_stamp = verify_launch()
                                if launch_stamp is not None:
                                    transport.linux_launch_stamp = launch_stamp
                            except (GuardError, OSError, subprocess.TimeoutExpired):
                                break
                        try:
                            if window is not None and (window.cancelled() or window.remaining() <= 0):
                                break
                            transport.restart()
                            replay_account = _read_account(transport)
                            try:
                                validate_account_pin(
                                    replay_account, manifest["account"]["emailSha256"]
                                )
                            except GuardError as error:
                                raise SafetyCheckError("account", str(error)) from error
                            replay_rates = _read_rate_limits(transport)
                            try:
                                _check_manager_binding(manifest_path, manifest, committed=True, rates=replay_rates)
                                _validate_replay_inventory(
                                    replay_rates, manifest["target"], raw_credit_id
                                )
                            except _ConsumeCancelled:
                                break
                            except GuardError as error:
                                raise SafetyCheckError("inventory", str(error)) from error
                            verify_live_clock()
                            if (
                                _cancellation_requested(manifest_path, manifest)
                                or not process_at <= now_func() < cutoff
                                or (window is not None and window.remaining() <= 0)
                            ):
                                break
                            write_started = False
                            replay_result = _consume_exact(
                                transport, raw_credit_id, idempotency_key,
                                write_guard=consume_write(replay_rates) if window is not None else None,
                            )
                            try:
                                replay_class = classify_consume_result(
                                    replay_result, had_ambiguous_transport=True
                                )
                            except GuardError:
                                indeterminate_failure_code = FAILURE_POST_DISPATCH_RESPONSE
                                break
                            if replay_class == "success":
                                consume_result = replay_result
                                classification = "success"
                                resolved = True
                                break
                            classification = "indeterminate"
                            indeterminate_failure_code = (
                                FAILURE_POST_DISPATCH_NO_CREDIT
                                if replay_result.get("outcome") == "noCredit"
                                else FAILURE_POST_DISPATCH_RESPONSE
                            )
                            break
                        except _ConsumeCancelled:
                            # The first write remains ambiguous, even if replay was cancelled.
                            break
                        except TransportError as error:
                            if error.after_write:
                                continue
                            break
                        except RpcError as error:
                            if _is_ambiguous_consume_timeout(error):
                                continue
                            indeterminate_failure_code = FAILURE_POST_DISPATCH_RPC
                            break
                        except ProtocolError:
                            indeterminate_failure_code = FAILURE_POST_DISPATCH_PROTOCOL
                            break
                        except GuardError as error:
                            indeterminate_failure_code = _guard_failure_code(
                                error, post_dispatch=True
                            )
                            break
                    if not resolved and classification != "success":
                        _update_manifest_state(
                            manifest_path,
                            manifest,
                            "INDETERMINATE",
                            armed=False,
                            phase="postDispatch",
                            failure_code=indeterminate_failure_code,
                        )
                        _log_event(manifest_path, manifest, "indeterminate", reason="ambiguous-dispatch")
                        _disable_task_best_effort(manifest["task"]["name"])
                        return RunResult("INDETERMINATE", message="consume result is ambiguous")

                if classification == "success":
                    assert consume_result is not None
                    outcome = str(consume_result["outcome"])
                    _update_manifest_state(
                        manifest_path,
                        manifest,
                        "SUCCEEDED",
                        armed=False,
                        phase="postDispatch",
                    )
                    _log_event(manifest_path, manifest, "succeeded", outcome=outcome)
                    _disable_task_best_effort(manifest["task"]["name"])
                    return RunResult("SUCCEEDED", outcome=outcome)
                if classification == "abort":
                    _update_manifest_state(
                        manifest_path,
                        manifest,
                        "FAILED",
                        armed=False,
                        phase="postDispatch",
                        failure_code=FAILURE_POST_DISPATCH_NO_CREDIT,
                    )
                    _log_event(manifest_path, manifest, "failed", outcome="noCredit")
                    _disable_task_best_effort(manifest["task"]["name"])
                    return RunResult("FAILED", outcome="noCredit")
                if classification == "indeterminate":
                    _update_manifest_state(
                        manifest_path,
                        manifest,
                        "INDETERMINATE",
                        armed=False,
                        phase="postDispatch",
                        failure_code=indeterminate_failure_code,
                    )
                    _log_event(
                        manifest_path,
                        manifest,
                        "indeterminate",
                        reason=indeterminate_reason,
                    )
                    _disable_task_best_effort(manifest["task"]["name"])
                    return RunResult(
                        "INDETERMINATE", message="consume result could not be confirmed"
                    )
                if classification == "retry":
                    retrying_nothing = True
                    write_started = False
                    # Anchor the absolute slot to the response, before the
                    # durable update or any clock revalidation can take time.
                    if window is not None:
                        received = window.elapsed()
                    wall = now_func()
                    retry_at = next_retry_at(
                        datetime.fromtimestamp(wall, UTC),
                        datetime.fromtimestamp(manifest["target"]["expiresAt"], UTC),
                    )
                    # The raw credit ID exists only in this process.  Keep a
                    # crash-safe terminal interpretation while sleeping so a
                    # process/PC loss can never leave a resumable-looking job
                    # that a later controller might recreate with a new key.
                    _update_manifest_state(
                        manifest_path,
                        manifest,
                        "INDETERMINATE",
                        armed=False,
                        phase="postDispatch",
                        failure_code=FAILURE_POST_DISPATCH_NOTHING,
                    )
                    if retry_at is None:
                        return _finish_nothing(manifest_path, manifest, "retry-cutoff")
                    if window is not None:
                        if not window.wait_for_retry(received, retry_at.timestamp() - wall):
                            return _finish_nothing(manifest_path, manifest, "retry-stopped")
                    else:
                        _wait_until(int(retry_at.timestamp()), sleeper=sleeper, now_func=now_func)
                    had_ambiguous = False
                    continue
                raise GuardError("internal consume state is invalid")
        except _ConsumeCancelled:
            if not live:
                raise
            if window is not None and retrying_nothing and not write_started:
                return _finish_nothing(manifest_path, manifest, "retry-cancelled")
            if window is not None and window.request_possible:
                raise
            return _finish_cancelled(manifest_path, manifest, before_first_write=window is not None)
        except GuardError:
            if live and manifest.get("state") == "DISPATCHING":
                _update_manifest_state(
                    manifest_path,
                    manifest,
                    "INDETERMINATE",
                    armed=False,
                    phase="postDispatch",
                    failure_code=FAILURE_POST_DISPATCH_UNCONFIRMED,
                )
            raise
        finally:
            transport.close()


def _record_live_guard_failure(manifest_path: Path, error: GuardError) -> None:
    """Make an armed one-shot job terminal when a live safety check fails."""
    task_name: str | None = None
    try:
        with ManifestLock(manifest_path):
            manifest = _load_json(manifest_path)
            _validate_manifest(manifest)
            if manifest.get("state") not in {"ARMED", "WAITING", "DISPATCHING", "INDETERMINATE"}:
                return
            execution = manifest.get("execution")
            post_dispatch = manifest.get("state") in {"DISPATCHING", "INDETERMINATE"} or (
                isinstance(execution, Mapping)
                and execution.get("phase") == "postDispatch"
            )
            failure_code = _guard_failure_code(error, post_dispatch=post_dispatch)
            if manifest.get("state") != "INDETERMINATE" or (
                isinstance(execution, Mapping)
                and execution.get("failureCode") is None
            ):
                terminal_state = "INDETERMINATE" if post_dispatch else "FAILED"
                _update_manifest_state(
                    manifest_path,
                    manifest,
                    terminal_state,
                    armed=False,
                    phase="postDispatch" if post_dispatch else "preDispatch",
                    failure_code=failure_code,
                )
            task_name = manifest["task"]["name"]
            _log_event(
                manifest_path,
                manifest,
                "guard-error",
                failureType=type(error).__name__,
                failureCode=failure_code,
            )
    except GuardError:
        return
    _disable_task_best_effort(task_name)


def run_guard(
    manifest_path: Path,
    *,
    live: bool,
    transport_factory: Callable[[Path, Path], AppServerTransport] = _new_transport,
    sleeper: Callable[[float], None] = time.sleep,
    now_func: Callable[[], float] = time.time,
    binary_observer: Callable[[Mapping[str, Any]], Mapping[str, str]] = _observe_pinned_binary,
    time_verifier: Callable[[], str] = _time_status,
    task_verifier: Callable[[str, Path, Mapping[str, Any]], None] = _validate_live_scheduled_task_contract,
) -> RunResult:
    path = manifest_path.resolve()
    window = _LinuxLiveWindow(path, sleeper, now_func) if live and _is_linux() else None

    def execute() -> RunResult:
        while True:
            try:
                # Each attempt repeats every check from the manifest onwards.
                return _run_guard_impl(
                    path,
                    live=live,
                    transport_factory=transport_factory,
                    sleeper=sleeper,
                    now_func=now_func,
                    binary_observer=binary_observer,
                    time_verifier=time_verifier,
                    task_verifier=task_verifier,
                    window=window,
                )
            except GuardError as error:
                if window is not None:
                    retry = window.wait_to_retry(error)
                    stopped = window.disarmed_while_waiting()
                    if stopped is not None:
                        return stopped
                    if retry:
                        continue
                if live:
                    _record_live_guard_failure(path, error)
                raise

    if live:
        # Lock ordering is a public invariant used by the manager:
        # controller.lock -> dispatch.lock -> manifest.lock.
        lock = DispatchLock(path)
        if window is None:
            lock.__enter__()
        else:
            # The manager holds the same lock for a routine sync, and this
            # one-shot timer does not fire again.
            stopped = window.acquire(lock)
            if stopped is not None:
                return stopped
        try:
            return execute()
        finally:
            lock.__exit__(None, None, None)
    return execute()


def _probe(exe: Path, codex_home: Path) -> dict[str, Any]:
    _validate_cli_schema(exe)
    binary = _binary_info(exe)
    with AppServerTransport(exe, codex_home) as transport:
        account = _read_account(transport)
        identity = _account_identity(account)
        rates = _read_rate_limits(transport)
        earliest = select_unique_earliest_credit(rates)
        pin = make_target_pin(earliest)
        rows = _safe_probe_rows(rates)
    return {
        "binary": {
            "path": binary.path,
            "version": binary.version,
            "sha256": binary.sha256,
            "signerSubject": binary.signer_subject,
        },
        "accountEmailSha256": identity.email_sha256,
        "availableCount": len(rows),
        "credits": rows,
        "recommended": {
            "creditHashPrefix": pin["creditIdSha256"][:12],
            "expiresAtUtc": _iso_utc(pin["expiresAt"]),
            "processAtUtc": _iso_utc(pin["expiresAt"] - PROCESS_LEAD_SECONDS),
        },
    }


def _enroll_unlocked(
    exe: Path,
    codex_home: Path,
    manifest_path: Path,
    *,
    force: bool,
    trusted_binary_info: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    if manifest_path.exists() and not force:
        raise GuardError(f"manifest already exists: {manifest_path}")
    _validate_cli_schema(exe)
    binary = (
        _trusted_linux_binary_info(exe, trusted_binary_info)
        if _is_linux() and trusted_binary_info is not None
        else _binary_info(exe)
    )
    with AppServerTransport(exe, codex_home) as transport:
        identity = _account_identity(_read_account(transport))
        rates = _read_rate_limits(transport)
        selected = select_unique_earliest_credit(rates)
        target = make_target_pin(selected)
    expires = target["expiresAt"]
    windows = os.name == "nt" and not _is_linux()
    managed_id = re.fullmatch(r"managed-([0-9a-f]{32})", manifest_path.stem)
    manifest: dict[str, Any] = {
        "schemaVersion": WINDOWS_MANIFEST_VERSION if windows else MANIFEST_SCHEMA_VERSION,
        "jobId": str(uuid.UUID(managed_id[1]) if managed_id else uuid.uuid4()),
        "createdAtUtc": _iso_utc(int(time.time())),
        "armed": False,
        "state": "UNARMED",
        "target": target,
        "account": {"emailSha256": identity.email_sha256},
        "runtime": {
            "codexHome": str(codex_home.resolve()),
            "codexExe": binary.path,
            "codexVersion": binary.version,
            "codexSha256": binary.sha256,
            "signerSubject": binary.signer_subject,
        },
        "schedule": {
            "triggerAtUtc": _iso_utc(expires - (WINDOWS_START_LEAD if windows else TASK_START_LEAD_SECONDS)),
            "processAtUtc": _iso_utc(expires - PROCESS_LEAD_SECONDS),
            "cutoffAtUtc": _iso_utc(expires - CUTOFF_LEAD_SECONDS),
            "expiresAtUtc": _iso_utc(expires),
        },
        "task": {"name": None},
        "execution": {
            "phase": "preDispatch",
            "result": None,
            "failureCode": None,
            "terminalAt": None,
        },
    }
    _validate_manifest(manifest)
    if managed_id:
        _check_manager_binding(manifest_path, manifest, committed=False, rates=rates)
    _atomic_write_json(manifest_path, manifest)
    _log_event(
        manifest_path,
        manifest,
        "enrolled",
        targetHashPrefix=target["creditIdSha256"][:12],
        expiresAtUtc=manifest["schedule"]["expiresAtUtc"],
    )
    return manifest


def _enroll(
    exe: Path,
    codex_home: Path,
    manifest_path: Path,
    *,
    force: bool,
    trusted_binary_info: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    with ManifestLock(manifest_path):
        manifest = _enroll_unlocked(
            exe,
            codex_home,
            manifest_path,
            force=force,
            trusted_binary_info=trusted_binary_info,
        )
        with contextlib.suppress(FileNotFoundError):
            _cancel_path(manifest_path).unlink()
        return manifest


def enroll_with_approved_cli_pin(
    *,
    codex_path: Path,
    codex_home: Path,
    manifest_path: Path,
    approved_pin: Mapping[str, Any],
    force: bool = False,
) -> dict[str, Any]:
    """Enroll on Linux with an exact, previously provenanced policy pin."""
    _assert_supported_linux_host()
    exe = _find_native_codex(str(codex_path))
    _trusted_linux_binary_info(exe, approved_pin)
    return _enroll(
        exe,
        codex_home.expanduser().resolve(),
        manifest_path.resolve(),
        force=force,
        trusted_binary_info=approved_pin,
    )


def _arm_unlocked(manifest_path: Path, task_name: str) -> dict[str, Any]:
    manifest = _load_json(manifest_path)
    _validate_manifest(manifest)
    if manifest["armed"] or manifest["state"] != "UNARMED":
        raise GuardError("manifest is not in the unarmed enrollment state")
    if not isinstance(task_name, str) or not task_name.strip():
        raise GuardError("Scheduled Task name is required")
    trigger = _parse_iso_utc(manifest["schedule"]["triggerAtUtc"])
    if time.time() > trigger - ARM_MINIMUM_MARGIN_SECONDS:
        raise GuardError("less than ten minutes remain before the task trigger")
    _check_manager_binding(manifest_path, manifest, committed=False)
    if manifest["schemaVersion"] == 3:
        try:
            corrected = VerifiedClock().now()
        except GuardError as error:
            raise GuardError("TIME_NOT_SYNCHRONIZED") from error
        if corrected > trigger - ARM_MINIMUM_MARGIN_SECONDS:
            raise GuardError("insufficient corrected trigger margin")
    else:
        _time_status()
    observed = _observe_pinned_binary(manifest)
    validate_binary_pin(_manifest_runtime_pin(manifest), observed)
    if _is_linux():
        _validate_scheduled_task_contract(task_name, manifest_path, manifest)
    else:
        _validate_task_exists(task_name)
    with AppServerTransport(
        Path(manifest["runtime"]["codexExe"]), Path(manifest["runtime"]["codexHome"])
    ) as transport:
        account = _read_account(transport)
        rates = _read_rate_limits(transport)
        _validate_live_context(manifest, account, rates)
    _check_manager_binding(manifest_path, manifest, committed=False, rates=rates)
    manifest["task"]["name"] = task_name
    _update_manifest_state(manifest_path, manifest, "ARMED", armed=True)
    _log_event(manifest_path, manifest, "armed", taskName=task_name)
    return manifest


def _arm(manifest_path: Path, task_name: str) -> dict[str, Any]:
    with ManifestLock(manifest_path):
        if _cancel_path(manifest_path).exists():
            raise GuardError("manifest has a cancellation request")
        return _arm_unlocked(manifest_path, task_name)


def _disarm(manifest_path: Path) -> tuple[dict[str, Any], bool]:
    """Request cancellation, returning (manifest, still_running)."""
    initial = _load_json(manifest_path)
    _validate_manifest(initial)
    _request_cancellation(manifest_path, initial)
    _disable_task_best_effort(initial["task"]["name"])
    try:
        with ManifestLock(manifest_path):
            manifest = _load_json(manifest_path)
            _validate_manifest(manifest)
            if manifest["state"] not in TERMINAL_STATES:
                _update_manifest_state(
                    manifest_path, manifest, "DISARMED", armed=False
                )
                _log_event(
                    manifest_path,
                    manifest,
                    "disarmed",
                    reason="user-requested",
                )
            return manifest, False
    except GuardError as error:
        if str(error) != "another guard instance is already running":
            raise
        return initial, True


def _check_cleanup_references(state: Path, path: Path, manifest: Mapping[str, Any]) -> None:
    # Even a legacy manifest without the managed- prefix can have been adopted.
    job = uuid.UUID(str(manifest["jobId"]))
    managed = path.name.startswith("managed-") or manifest["schemaVersion"] == WINDOWS_MANIFEST_VERSION
    for name in ("policy.json", "enrollment.json", "python-replacement.json", "install-verification.json"):
        record = state / name
        try:
            info = record.lstat()
        except FileNotFoundError:
            if name == "policy.json" and managed:
                raise GuardError("Cannot verify the manager policy. Keep this reservation.")
            continue
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise GuardError("Cannot verify the manager record. Keep this reservation.")
        saved = _load_json(record, manifest=False)
        if name == "enrollment.json":
            referenced = uuid.UUID(str(saved["jobId"])) == job
        elif name == "install-verification.json":
            referenced = not isinstance(saved.get("files"), Mapping) or path.name in saved["files"]
        else:
            ref = saved["currentJob"]
            if ref is None:
                continue
            referenced = (not isinstance(ref, Mapping) or uuid.UUID(str(ref["jobId"])) == job
                          or not isinstance(ref["manifestPath"], str)
                          or not Path(ref["manifestPath"]).is_absolute()
                          or Path(ref["manifestPath"]).resolve() == path)
        if referenced:
            raise GuardError("The manager still tracks this reservation. Keep its record.")


def _check_cleanup_units(path: Path, manifest: Mapping[str, Any]) -> bool:
    task = manifest["task"]["name"]
    if task is None:
        return False
    job = uuid.UUID(str(manifest["jobId"]))
    suffix = f"{manifest['target']['creditIdSha256'][:12]}-{job.hex[:8]}"
    if task != f"codex-reset-consume-{suffix}.timer":
        raise GuardError("The timer does not match this reservation.")
    directory = _systemd_user_unit_directory()
    _secure_systemd_unit_directory(directory)
    timer, service = (directory / name for name in _systemd_unit_names(task))
    if manifest["state"] == "CLEANED" and not any(os.path.lexists(p) for p in (timer, service)):
        # Older cleanup could unlink a service while it was still running.
        if _systemd_query(["list-units", "--all", "--plain", "--no-legend", "--no-pager",
                           "--full", timer.name, service.name]).strip():
            raise GuardError("The removed reservation is still loaded.")
        return False
    # Older installations can pin a different interpreter or guard. Check
    # the service's manifest binding without running either of those files.
    unit = _parse_systemd_unit_file(timer)["Timer"]["Unit"]
    command = shlex.split(_parse_systemd_unit_file(service)["Service"]["ExecStart"])
    if (unit != service.name or len(command) != 7 or command[3:5] != ["run", "--manifest"]
            or _decode_systemd_literal_percent(command[5], "ExecStart") != str(path)
            or command[6] != "--live"):
        raise GuardError("The service does not match this reservation.")
    _require_stopped_linux_units(timer, service)
    return True


def _cleanup_linux(path: Path, *, purge: bool) -> dict[str, Any]:
    """Direct cleanup retires detached history. Only disarm requests cancellation."""
    try:
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise GuardError("Invalid reservation file.")
        path = path.resolve()
        dispatch = DispatchLock(path)
        state = dispatch.path.parent
        with ManifestLock(state / "controller"), dispatch:
            manifest = _load_json(path)
            _validate_manifest(manifest)
            result = manifest["state"]
            execution = manifest.get("execution", {})
            failure = execution.get("failureCode")
            if (manifest["armed"] or result not in TERMINAL_STATES or result == "INDETERMINATE"
                    or (failure and failure.startswith("POST_DISPATCH_")
                        and failure not in {FAILURE_POST_DISPATCH_NO_CREDIT, FAILURE_POST_DISPATCH_NOTHING})
                    or (execution.get("phase") == "postDispatch"
                        and result not in {"SUCCEEDED", "NO_ACTION", "CLEANED"}
                        and failure != FAILURE_POST_DISPATCH_NO_CREDIT)):
                raise GuardError("Cleanup requires a stopped reservation with a known result.")
            _check_cleanup_references(state, path, manifest)
            with ManifestLock(path) as lock:
                _cancellation_requested(path, manifest)  # Validate any existing marker.
                remove_units = _check_cleanup_units(path, manifest)
                if _load_json(path) != manifest:
                    raise GuardError("Reservation changed during cleanup.")
                log = _log_path(path, manifest)
                if purge and (log.parent.is_symlink() or (state / "logs.lock").is_symlink()):
                    raise GuardError("Invalid log directory or lock.")
                with ManifestLock(state / "logs") if purge else contextlib.nullcontext():
                    if remove_units and not _delete_task_best_effort(manifest["task"]["name"]):
                        raise GuardError("Could not remove the scheduled job. The record was kept.")
                    if purge:
                        log.unlink(missing_ok=True)
                        _cancel_path(path).unlink(missing_ok=True)
                        path.unlink()
                    else:
                        _update_manifest_state(path, manifest, "CLEANED", armed=False)
                        _log_event(path, manifest, "cleaned", purge=False)
            if purge:
                lock.path.unlink(missing_ok=True)
        return manifest
    except (OSError, KeyError, TypeError, ValueError, RuntimeError) as error:
        raise GuardError("Cannot verify or clean up the reservation.") from error


def _status_view(manifest: Mapping[str, Any]) -> dict[str, Any]:
    view = {
        "jobId": manifest["jobId"],
        "armed": manifest["armed"],
        "state": manifest["state"],
        "targetHashPrefix": manifest["target"]["creditIdSha256"][:12],
        "schedule": manifest["schedule"],
        "codexVersion": manifest["runtime"]["codexVersion"],
        "taskName": manifest["task"]["name"],
    }
    if manifest["schemaVersion"] >= 2:
        view["execution"] = dict(manifest["execution"])
    return view


def _print_line_if_available(value: str, stream: Any | None) -> None:
    if stream is not None:
        print(value, file=stream)


def _print_json(value: object) -> None:
    _print_line_if_available(
        json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True),
        sys.stdout,
    )


def _print_error(error: GuardError) -> None:
    _print_line_if_available(
        f"error: {redact_for_log(str(error))}",
        sys.stderr,
    )


def _default_codex_home() -> Path:
    return Path(os.environ.get("CODEX_HOME", str(Path.home() / ".codex"))).expanduser()


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Fail-closed Codex usage-limit-reset guard")
    parser.add_argument("--version", action="version", version=f"%(prog)s {APP_VERSION}")
    subparsers = parser.add_subparsers(dest="command", required=True)

    def add_runtime_options(command: argparse.ArgumentParser) -> None:
        command.add_argument("--codex-path", help="absolute global npm native Codex path")
        command.add_argument("--codex-home", type=Path, default=_default_codex_home())

    probe = subparsers.add_parser("probe", help="read-only account and usage-limit-reset probe")
    add_runtime_options(probe)
    probe.add_argument("--json", action="store_true", help="emit sanitized JSON")

    enroll = subparsers.add_parser("enroll", help="pin the unique earliest usage limit reset")
    add_runtime_options(enroll)
    enroll.add_argument("--earliest", action="store_true", required=True)
    enroll.add_argument("--manifest", type=Path, required=True)
    enroll.add_argument("--force", action="store_true")

    run = subparsers.add_parser("run", help="validate or execute an enrolled job")
    run.add_argument("--manifest", type=Path, required=True)
    run.add_argument("--live", action="store_true")

    arm = subparsers.add_parser("arm", help="arm a registered one-shot task")
    arm.add_argument("--manifest", type=Path, required=True)
    arm.add_argument("--task-name", required=True)
    arm.add_argument("--codex-path", help=argparse.SUPPRESS)

    status = subparsers.add_parser("status", help="show sanitized job status")
    status.add_argument("--manifest", type=Path, required=True)

    disarm = subparsers.add_parser("disarm", help="disarm and disable a job")
    disarm.add_argument("--manifest", type=Path, required=True)

    cleanup = subparsers.add_parser("cleanup", help="delete the scheduled one-shot job")
    cleanup.add_argument("--manifest", type=Path, required=True)
    cleanup.add_argument("--purge", action="store_true", help="also delete manifest and log")

    revalidate = subparsers.add_parser(
        "revalidate-cli", help="read-only validation after a Codex CLI update"
    )
    add_runtime_options(revalidate)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    try:
        if args.command == "probe":
            exe = _find_native_codex(args.codex_path)
            result = _probe(exe, args.codex_home)
            _print_json(result)
            return 0
        if args.command == "enroll":
            exe = _find_native_codex(args.codex_path)
            manifest = _enroll(
                exe, args.codex_home, args.manifest.resolve(), force=args.force
            )
            _print_json(_status_view(manifest))
            return 0
        if args.command == "run":
            result = run_guard(args.manifest, live=args.live)
            _print_json({"state": result.state, "outcome": result.outcome, "message": result.message})
            return 0 if result.state in {"DRY_RUN_OK", "SUCCEEDED", "NO_ACTION", "DISARMED"} else 2
        if args.command == "arm":
            manifest = _arm(args.manifest.resolve(), args.task_name)
            _print_json(_status_view(manifest))
            return 0
        if args.command == "status":
            manifest = _load_json(args.manifest.resolve())
            _validate_manifest(manifest)
            _print_json(_status_view(manifest))
            return 0
        if args.command == "disarm":
            path = args.manifest.resolve()
            manifest, still_running = _disarm(path)
            view = _status_view(manifest)
            view["cancellationRequested"] = True
            if still_running:
                view["state"] = "CANCEL_REQUESTED"
            _print_json(view)
            return 0
        if args.command == "cleanup":
            if _is_linux():
                manifest = _cleanup_linux(args.manifest, purge=args.purge)
                if not args.purge:
                    _print_json(_status_view(manifest))
                return 0
            path = args.manifest.resolve()
            initial = _load_json(path)
            _validate_manifest(initial)
            _request_cancellation(path, initial)
            _disable_task_best_effort(initial["task"]["name"])
            try:
                lock = ManifestLock(path)
                lock.__enter__()
            except GuardError as error:
                if str(error) == "another guard instance is already running":
                    raise GuardError(
                        "cancellation was requested; rerun cleanup after the live guard exits"
                    ) from error
                raise
            try:
                manifest = _load_json(path)
                _validate_manifest(manifest)
                task_name = manifest["task"]["name"]
                if task_name:
                    _delete_task_best_effort(task_name)
                _update_manifest_state(path, manifest, "CLEANED", armed=False)
                _log_event(path, manifest, "cleaned", purge=bool(args.purge))
                log_path = _log_path(path, manifest)
            finally:
                lock.__exit__(None, None, None)
            if args.purge:
                with contextlib.suppress(FileNotFoundError):
                    log_path.unlink()
                with contextlib.suppress(FileNotFoundError):
                    path.unlink()
                with contextlib.suppress(FileNotFoundError):
                    _cancel_path(path).unlink()
                with contextlib.suppress(FileNotFoundError):
                    path.with_suffix(path.suffix + ".lock").unlink()
            else:
                _print_json(_status_view(manifest))
            return 0
        if args.command == "revalidate-cli":
            exe = _find_native_codex(args.codex_path)
            result = _probe(exe, args.codex_home)
            _print_json(
                {
                    "compatible": True,
                    "binary": result["binary"],
                    "availableCount": result["availableCount"],
                }
            )
            return 0
        raise GuardError("unknown command")
    except GuardError as error:
        _print_error(error)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
