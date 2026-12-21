# Codex Usage Limit Reset Manager

Automatically use your [Codex banked reset](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex) **about 5 minutes before it expires**.

If you have several under **Usage limit resets**, the manager schedules the one that expires first. It never buys a reset.

[Windows x64 · v3.0.0-beta.4][release] · [Korean](README.ko.md)

![Windows manager showing a sample reset scheduled for 09:55, five minutes before expiry](docs/images/manager-native.png)

## Windows 10/11 (x64)

1. Install Codex CLI 0.144.1+ globally with npm in the default location, then sign in.
2. Download [`CodexResetManager-x64.exe`][exe]. This beta is unsigned, so check its SHA-256 against [`SHA256SUMS.txt`][checksums] before running it.
3. Choose **Install → Start automatic use**. A time under **Scheduled use** confirms your reservation.

- Press **F5** to refresh the schedule without using a reset. While paused, F5 runs **Check status** and leaves automatic use off.
- **Pause automatic use** cancels the reservation. The reset stays in your account.
- **X** hides the window in the tray. Scheduled tasks keep running even if you exit the manager. Reopen it from Start.

<details>
<summary>Windows beta 4 · Paused view, schedule details and logs</summary>

The manager uses the Windows title bar and a monochrome reset clock icon. When paused, choose **Start automatic use** to check for a new reservation.

![Paused manager with Check status and Start automatic use](docs/images/manager-native-paused.png)

Open **Details** to see the last sync, the last result and any error code. The panel respects the Windows animation setting.

![Expanded schedule details with the last sync and result](docs/images/manager-native-details.png)

**Open log folder** shows local logs. Each new entry triggers cleanup of records older than 90 days, then the oldest remaining records if the combined logs exceed 2 MB. This includes older Windows manager logs. Reservations and installation backups are kept separately.

</details>

Updating? Select **Exit UI** in the tray before running the new EXE. [Update and recovery guide](native/README.md#upgrade-and-recovery)

<details>
<summary>Linux (systemd, command line)</summary>

Use a logged-in systemd session with a synchronized clock, CPython 3.11+ outside a virtual environment, and a signed-in global npm installation of Codex CLI 0.144.1+. WSL and user lingering aren't supported.

From the project folder, without `sudo`:

```sh
sh setup-linux.sh
~/.local/bin/codex-reset-manager enable
~/.local/bin/codex-reset-manager status --json
```

To stop, run `~/.local/bin/codex-reset-manager pause`. If an update conflicts with an active reservation, wait for it to finish or pause before setup and enable again afterward.

</details>

**Enable automation on only one computer per Codex account.** Stay signed in and online around the scheduled time.

If you use a scheduled reset yourself, the next check (every 30 minutes or **Refresh schedule**) schedules the next eligible reset once the old one disappears.

[release]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/tag/v3.0.0-beta.4
[exe]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.4/CodexResetManager-x64.exe
[checksums]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.4/SHA256SUMS.txt
