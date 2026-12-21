# Codex Usage Limit Reset Manager

Automatically use your [Codex banked reset](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex) **about 5 minutes before it expires**.

If you have several under **Usage limit resets**, the manager schedules the one that expires first. It never buys a reset.

[Windows x64 · v3.0.0-beta.6][release] · [Korean](README.ko.md)

**New in beta 6** — If a Windows update stops midway, [check the backup and reservation](native/README.md#upgrade-and-recovery) before restoring. The manager now explains how to fix Codex CLI installation, path and version errors.

![Windows manager showing a sample reset scheduled for 09:55, five minutes before expiry](docs/images/manager-native.png)

## Windows 10/11 (x64)

1. Install Codex CLI 0.144.1+ globally with npm in the default location, then sign in.
2. Download [`CodexResetManager-x64.exe`][exe]. This beta is unsigned, so check its SHA-256 against [`SHA256SUMS.txt`][checksums] before running it.
3. Choose **Install → Start automatic use**. A time under **Scheduled use** confirms your reservation.

- Press **F5** to refresh the schedule without using a reset. While paused, F5 runs **Check status** and leaves automatic use off.
- **Pause automatic use** cancels the reservation. The reset stays in your account.
- **X** hides the window in the tray. Scheduled tasks keep running even if you exit the manager. Reopen it from Start.

**Notifications** — Scheduling, the 30-minute sync, temporary clock or connection errors, recovery and successful use stay quiet. When the window is hidden or minimized, the tray can send a silent alert for failed or unconfirmed use, or a problem that blocks automation. Each blocking error code can alert at most once in 24 hours while the manager stays running. Check **Details** for the current status.

<details>
<summary>Windows · Pause, details and logs</summary>

The manager uses the Windows title bar and a monochrome reset clock icon. When paused, choose **Start automatic use** to check for a new reservation.

![Paused manager with Check status and Start automatic use](docs/images/manager-native-paused.png)

Open **Details** to see the last successful sync, the last result and any error code. The panel respects the Windows animation setting.

![Expanded schedule details with the last successful sync and result](docs/images/manager-native-details.png)

**Open log folder** shows local logs. Each new entry triggers cleanup of records older than 90 days, then the oldest remaining records if the combined logs exceed 2 MB. This includes older Windows manager logs. Reservations and installation backups are kept separately.

</details>

## Updating Windows

Select **Exit UI** in the tray, open the new EXE and choose **Update**. Leave automatic use on to keep a compatible reservation. Check the scheduled time afterward.

<details>
<summary>Interrupted updates and troubleshooting</summary>

If setup was interrupted, choose **Check recovery**. This checks the backup without changing settings or scheduled tasks. Choose **Restore** and confirm only if the displayed reservation matches your previous schedule. [Recovery guide](native/README.md#upgrade-and-recovery)

![Windows setup offering Check recovery after an interrupted update](docs/images/manager-native-recovery.png)

If a time check fails, the manager shows whether it kept the reservation. Expand **Details** to see the last successful sync and the error code.

![Existing reservation and last successful sync after a time check failed](docs/images/manager-native-time.png)

For Codex CLI errors, follow the instruction shown for the missing package, installation path or unsupported version.

![CLI path troubleshooting while a reservation remains scheduled](docs/images/manager-native-cli.png)

</details>

## Linux

<details>
<summary>Installation and updates with systemd</summary>

Use a logged-in systemd session with a synchronized clock, CPython 3.11+ outside a virtual environment, and a signed-in global npm installation of Codex CLI 0.144.1+. WSL and user lingering aren't supported.

**Beta 6 validation** — Ubuntu 24.04.5 LTS guests on emulated x64 and ARM64 ran with Python 3.12.3 and systemd 255.4. Both ran the official Codex CLI 0.144.1 binary in a temporary npm layout for version and local hash checks. User-session tests used temporary timers and stub services to check scheduling, pause and restart. Setup now waits for a running one-shot sync. Physical ARM64 hardware, signed-in use and live resets remain untested.

Download and extract the [beta 6 source archive][source]. For a new installation, run these commands from the project folder without `sudo`.

```sh
sh setup-linux.sh
~/.local/bin/codex-reset-manager enable
~/.local/bin/codex-reset-manager status
```

Use `status` to check the reservation, local times and last result. Run `doctor` for diagnostics. Scripts can continue to use `status --json`. Scheduled syncs no longer print routine status reports to the journal. Errors still appear.

**Log retention** — The manager and individual jobs keep up to 90 days of JSONL logs, with a combined limit of 2 MB (2,000,000 bytes). Writes and scheduled syncs remove the oldest records first. This excludes reservations and the systemd journal. Copy any older logs you need outside the log folder before updating.

To update, run `sh setup-linux.sh` from the new source folder. If an active reservation blocks installation, wait for it to finish and run setup again. To stop automatic use and cancel the current reservation, run `~/.local/bin/codex-reset-manager pause`.

</details>

**Enable automation on only one computer per Codex account.** Stay signed in and online around the scheduled time.

If you use a scheduled reset yourself, the next check (every 30 minutes or **Refresh schedule**) schedules the next eligible reset once the old one disappears.

[release]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/tag/v3.0.0-beta.6
[source]: https://github.com/godxxy1229/codex-banked-reset-manager/archive/refs/tags/v3.0.0-beta.6.tar.gz
[exe]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.6/CodexResetManager-x64.exe
[checksums]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.6/SHA256SUMS.txt
