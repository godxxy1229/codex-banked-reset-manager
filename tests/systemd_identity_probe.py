"""Temporary systemd service for the opt-in identity test. No dispatch path."""

import json
import os
from pathlib import Path
import re
import sys
import time


def verify() -> None:
    sys.path.insert(0, str(Path(__file__).parent))
    import validator

    path = Path(sys.argv[3])
    data = json.loads(path.read_text(encoding="utf-8"))
    timer = data["timer"]
    if not re.fullmatch(r"codex-reset-t04-[a-f0-9]{12}-job\.timer", timer):
        raise ValueError("unexpected timer")
    # Same substitutions as the parent test. PID, InvocationID, timer state,
    # command line and all other properties come from the running user manager.
    validator.__file__ = __file__
    validator.SYSTEMD_CONSUME_TIMER_RE = re.compile(re.escape(timer))
    validator._systemd_user_unit_directory = lambda: Path(data["directory"])
    show = validator._systemd_show

    def runtime_show(name, properties):
        result = show(name, properties)
        if name == timer and result.get("UnitFileState") == "enabled-runtime":
            result["UnitFileState"] = "enabled"
        return result

    validator._systemd_show = runtime_show
    validator._validate_scheduled_task_contract(
        timer, path, data["manifest"], require_live_identity=True
    )


if __name__ == "__main__":
    marker = Path("job.marker")
    try:
        verify()
    except Exception as exc:
        outcome = f"{type(exc).__name__}: {exc}"
    else:
        outcome = f"verified {os.getpid()}"
    temp = marker.with_suffix(".tmp")
    temp.write_text(outcome, encoding="utf-8")
    temp.replace(marker)
    # Keep the oneshot service activating until the parent checks both units.
    deadline = time.monotonic() + 30
    while marker.exists() and time.monotonic() < deadline:
        time.sleep(0.1)
