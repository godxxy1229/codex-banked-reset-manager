# Codex Usage Limit Reset Manager

Automatically use your [Codex banked reset](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex) **about 5 minutes before it expires**.

If you have several under **Usage limit resets**, the manager schedules the one that expires first. It never buys a reset.

[Windows x64 · v3.0.0-beta.7][release] · [Korean](README.ko.md)

**Beta 7** distinguishes a temporary sync issue from a reservation on hold. Windows finishes pending cleanup after a pause. Linux setup can recover when a reservation’s Python interpreter is missing.

![Windows manager showing a sample reset scheduled for 09:55, five minutes before expiry](docs/images/manager-native.png)

## Windows 10/11 (x64)

1. Install Codex CLI 0.144.1+ globally with npm in the default location, then sign in.
2. Download [`CodexResetManager-x64.exe`][exe]. This beta is unsigned, so check its SHA-256 against [`SHA256SUMS.txt`][checksums] before running it.
3. Choose **Install → Start automatic use**. A time under **Scheduled use** confirms your reservation.

- **Refresh schedule** (F5) checks for a reservation without using a reset. While paused, it becomes **Check status**.
- **Pause automatic use** stops new requests. If a request was already sent, check **Details** for its result.
- **X** hides the window in the tray. Scheduled tasks keep running even if you exit the manager. Reopen it from Start.

**Notifications** — Scheduling, the 30-minute sync, temporary clock or connection errors, recovery and successful use stay quiet. When the window is hidden or minimized, the tray can send a silent alert for failed or unconfirmed use, or a problem that blocks automation. Each blocking error code can alert at most once in 24 hours while the manager stays running. Check **Details** for the current status.

<details>
<summary>Windows · Reservation status, pause and logs</summary>

**On hold** means the reservation cannot run even though its time is still visible. Check the indicated sign-in or CLI issue and press **Refresh schedule**. **Reservation kept** means a transient sync issue left the reservation in place.

![Reservation on hold until sign-in is checked](docs/images/manager-native-hold.png)

When **Reservation cleanup pending** appears, automatic use is already off. The next sync retries cleanup. Choose **Finish cleanup** (F5) to retry immediately.

![Automatic use paused while reservation cleanup is pending](docs/images/manager-native-cleanup.png)

When there is no new reservation, the manager shows a recent failure or uncertain result. A reservation past its cutoff without a confirmed outcome is marked unconfirmed.

![No upcoming reservation and a recent failure](docs/images/manager-native-result.png)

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

**Beta 7 validation** · Debian 12 on QEMU passed 156 checks per architecture on x64 and ARM64. Tests used Python 3.11.2, systemd 252, temporary timers and stub services for scheduling, pause, restart and Python recovery. Physical ARM64 devices and live resets remain untested.

Download and extract the [beta 7 source archive][source]. For a new installation, run these commands from the project folder without `sudo`.

```sh
sh setup-linux.sh
~/.local/bin/codex-reset-manager enable
~/.local/bin/codex-reset-manager status
```

Use `status` to check the reservation, local times and last result. Run `doctor` for diagnostics. Scripts can continue to use `status --json`. Scheduled syncs no longer print routine status reports to the journal. Errors still appear.

**Log retention** — The manager and individual jobs keep up to 90 days of JSONL logs, with a combined limit of 2 MB (2,000,000 bytes). Writes and scheduled syncs remove the oldest records first. This excludes reservations and the systemd journal. Copy any older logs you need outside the log folder before updating.

To update, run `sh setup-linux.sh` from the new source folder. If an active reservation blocks installation, wait for it to finish and run setup again. To stop automatic use and cancel the current reservation, run `~/.local/bin/codex-reset-manager pause`.

**Python recovery in the beta 7 source** — If the old Python still works, use the suggested `--python-path` to keep the reservation. If that interpreter is missing or incompatible and setup offers recovery, `sh setup-linux.sh --pause-and-replace-python` **cancels the reservation and leaves automatic use paused**. If the request may have been sent, wait for expiry. A failed installation after the pause cannot restore the cancelled reservation. After setup, run `~/.local/bin/codex-reset-manager enable` to resume.

</details>

**Enable automation on only one computer per Codex account.** Stay signed in and online around the scheduled time.

If you use a scheduled reset yourself, the next check (every 30 minutes or **Refresh schedule**) schedules the next eligible reset once the old one disappears.

[release]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/tag/v3.0.0-beta.7
[source]: https://github.com/godxxy1229/codex-banked-reset-manager/archive/refs/tags/v3.0.0-beta.7.tar.gz
[exe]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.7/CodexResetManager-x64.exe
[checksums]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.7/SHA256SUMS.txt
