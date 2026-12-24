#!/usr/bin/env bash
# Finds a systemd user manager for the CI user without enabling lingering.
# 1. Reuse an already connected user session (no administrator rights).
# 2. On GitHub Actions only, start the CI-only user@UID.service. The workflow
#    stops it again in a cleanup step.
# Reports only and never fails. Writes status, mode and reason to GITHUB_OUTPUT.
# The workflow passes the status to ci_python_suite.py --require-systemd, which
# fails the job when the session is unavailable.
set -u
uid="$(id -u)"
runtime="${XDG_RUNTIME_DIR:-/run/user/${uid}}"
status=unavailable mode=none reason=""

user_bus_ready() {
    [ -S "${runtime}/bus" ] &&
        XDG_RUNTIME_DIR="${runtime}" DBUS_SESSION_BUS_ADDRESS="unix:path=${runtime}/bus" \
            systemctl --user show-environment >/dev/null 2>&1
}

if [ "$(cat /proc/1/comm 2>/dev/null)" != systemd ]; then
    reason="PID 1 is not systemd"
elif user_bus_ready; then
    status=available mode=existing
elif [ "${GITHUB_ACTIONS:-}" = true ] &&
    [ "$(systemctl show --property=ActiveState --value "user@${uid}.service")" = inactive ] &&
    sudo -n systemctl start "user@${uid}.service" 2>/dev/null; then
    runtime="/run/user/${uid}"
    for _ in $(seq 1 30); do
        user_bus_ready && { status=available mode=ci-user-service; break; }
        sleep 1
    done
    [ "${status}" = available ] || { mode=ci-user-service; reason="user@${uid}.service bus did not appear in 30 s"; }
else
    state="$(systemctl show --property=ActiveState --value "user@${uid}.service" 2>/dev/null)"
    reason="no connected user session and user@${uid}.service (${state:-unknown}) could not be started"
fi

if [ "${status}" = available ] && [ -n "${GITHUB_ENV:-}" ]; then
    printf 'XDG_RUNTIME_DIR=%s\nDBUS_SESSION_BUS_ADDRESS=unix:path=%s/bus\n' "${runtime}" "${runtime}" >>"${GITHUB_ENV}"
fi
[ -n "${GITHUB_OUTPUT:-}" ] && printf 'status=%s\nmode=%s\nreason=%s\n' "${status}" "${mode}" "${reason}" >>"${GITHUB_OUTPUT}"
echo "systemd user session: ${status} (mode=${mode}${reason:+, ${reason}})"
exit 0
