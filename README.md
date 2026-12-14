# Codex Usage Limit Reset Manager

A small open-source Codex reset scheduler. Automatically use one saved OpenAI Codex usage limit reset **about five minutes before it expires**. Windows uses a native Rust app; Linux uses Python and systemd.

ChatGPT calls these **Usage limit resets**. Older posts may call them **Codex reset credits**. “Codex auto redeem reset” or “Codex auto reset reserve” means scheduling an existing reset, not adding quota.

[Korean](README.ko.md) · [Download Windows beta](https://github.com/godxxy1229/codex-usage-limit-auto-reset/releases/tag/v3.0.0-beta.2)

![Windows manager showing automatic use and a scheduled reset](docs/images/manager-native.png)

*Actual Windows UI with sample data.*

## Quick start — Windows 10/11 x64

1. Sign in to Codex CLI 0.144.1 or newer, installed through global npm in its default location.
2. Download `CodexResetManager-x64.exe` from the [release](https://github.com/godxxy1229/codex-usage-limit-auto-reset/releases/tag/v3.0.0-beta.2). This beta is unsigned; compare its SHA-256 with the published checksum.
3. Open the EXE, choose **Install**, then **Start automatic use**. **Automatic · On** is the setting; look for a **Scheduled use** time to confirm a reservation.

No Python, PowerShell 7 or administrator rights required. Reopen **Codex Usage Limit Reset Manager** from Start. Change language under **Details → Display language**.

**Refresh schedule** checks the saved schedule without using a reset. The activity bar shows when a check is running. Pausing cancels the reservation, not the reset. Closing the window hides it in the tray.

Updating? Choose **Exit UI** in the tray before opening the new EXE. An active reservation must match the same account, target and schedule with at least 10 minutes before the trigger. See [recovery notes](native/README.md) if interrupted. Don't run the old Python `setup.cmd` after migration.

## Quick start — Linux

Linux support is intentionally small and headless. It targets native, systemd-based Linux with Ubuntu 24.04 LTS as the reference platform; Rocky Linux 9.5 x86-64 has also been validated. WSL, non-systemd distributions, standalone Codex installations, Linux GUI/tray integration, root services, and user lingering are not supported. The installer refuses a user account that already has systemd lingering enabled so jobs cannot continue after logout.

Requirements:

- A logged-in systemd user session with synchronized system time
- A final-release, GIL-enabled base installation of CPython 3.11 or later
- A global **npm** installation of Codex CLI `0.144.1` or later on x86-64 or ARM64
- A signed-in Codex CLI account

Install as the normal user; do not use `sudo`:

```sh
chmod +x setup-linux.sh
./setup-linux.sh
~/.local/bin/codex-reset-manager status --json
~/.local/bin/codex-reset-manager enable
```

New Linux installations start paused. Use the full wrapper path immediately after installation because `~/.local/bin` may not enter the current shell's `PATH` until the next login. The installer performs a read-only npm signature/provenance check, stores content-addressed runtimes under `~/.local/share/codex-usage-limit-auto-reset`, installs the command in `~/.local/bin`, and registers only `systemd --user` units. It pins the resolved `CODEX_HOME`, the verified npm launcher, and a deterministic runtime `PATH` into both the unit and wrapper; a reinstall keeps those pins unless `--codex-home /absolute/path` or `--npm-path /absolute/path/to/npm` is supplied. Rerun `setup-linux.sh` to update the installed runtimes. Keep the selected Python and Node.js/npm installations in place.

## How it works

`ManagerSync` runs at Windows sign-in or about one minute after the Linux user manager starts, then every 30 minutes. It checks the account, clock, Codex CLI, and complete list of resets, maintains at most one reservation, and never uses a reset.

One task uses only the selected reset about **5 minutes before expiry**. New Windows tasks start 8 min 45 sec early (Linux: 5 min 45 sec) and wait. No new request is sent in the last 15 seconds. Allow at least 49 minutes on Windows or 46 on Linux for a check and the 10-minute registration margin, plus any clock skew and delays.

### If a check fails

Windows uses its synchronized clock first. Otherwise the app checks `time.windows.com` and `time.cloudflare.com`. Both must reply within 1 second, agree within 1 second, and be within ±3 minutes of the PC. **Adjusted internally** means only the app adjusts its timing. Linux still requires OS synchronization.

Temporary clock or connection errors can leave a verified reservation in place. A fresh check is required before use. Choose **Refresh schedule** or wait for the next 30-minute check while signed in. Use `status --json` and `doctor` for read-only diagnostics. If the app is outdated, rerun setup without removing the existing installation.

When the global Codex CLI changes, `ManagerSync` automatically revalidates it read-only: version, platform trust, required app-server contracts, account, and full reset list. Windows verifies Authenticode; Linux verifies npm registry signatures, GitHub provenance, and the native executable hash. Only validated CLI updates are approved for future reservations.

## Important notes

- **X** hides the manager in the notification area. **Exit UI** closes only the window and tray icon. Neither pauses automatic use; the Start Menu shortcut reopens the manager.
- **Pause** (or `pause`) stops automation, requests cancellation of the active reservation, and prevents the next one.
- Tasks run only while the current user is logged on. Windows one-shot tasks retain `WakeToRun`; Linux timers never wake the machine. A persistent Linux timer may catch up after resume only while the user manager is available, and the guard still refuses work after its cutoff.
- Linux has no manager window or tray icon. Use `codex-reset-manager status --json`, `enable`, `pause`, `sync --scheduled`, and `doctor`.
- Do not enable automatic use for the same Codex account on multiple PCs. Independent installations may compete for the same reset.

## Safety

- Account reads and reset use go only through the local app-server exposed by Codex CLI.
- Policy, logs, UI, and notifications do not persist or display raw internal credit IDs, email addresses, tokens, or idempotency keys.
- Incomplete or ambiguous data, account changes, clock problems, incompatible CLIs, and changed contracts fail closed.
- Each reset is pinned to its preselected exact internal ID. An indeterminate result remains a barrier until that reset expires and disappears; the controller does not guess or move on to a later reset.

[Windows build, test and recovery instructions](native/README.md)
