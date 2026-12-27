# Codex Usage Limit Reset Manager

Automatically use your [Codex banked reset](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex) **about 5 minutes before it expires**.

If you have several under **Usage limit resets**, the manager schedules the one that expires first. It never buys a reset.

[Windows x64 · v3.0.0-beta.14][release] · [Linux source][source] · [Korean](README.ko.md)

**v3.0.0-beta.14 prerelease** · Windows holds automatic use if a scheduled reset task is missing or disabled. On Linux, a pause survives an interruption and `doctor` now explains how to fix a failed background sync.

![Windows manager showing a sample reset scheduled for 09:55, five minutes before expiry](docs/images/manager-native.png)

## Windows 10/11 (x64)

The [window scaling API](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setprocessdpiawarenesscontext) requires at least Windows 10 version 1703. Current runtime testing targets Windows 11.

On Windows 11 ARM64, the same x64 app runs under emulation.

1. Install Codex CLI 0.144.1+ globally with npm in the default location, then sign in.
2. Download [`CodexResetManager-x64.exe`][exe]. This beta is unsigned, so check its SHA-256 against [`SHA256SUMS.txt`][checksums] before running it.
3. Choose **Install**. Automatic use starts paused. Select **Start automatic use** on only one PC per account. A time under **Scheduled use** confirms your reservation.

<details>
<summary>First use · How do I read the schedule?</summary>

The left time is when the manager plans to use the reset. The right time is when it expires. Keep the PC on, signed in and online. Future resets are scheduled automatically while automatic use is on.

Press **F1** or select **Quick guide** in setup, **Details** or the tray. The four examples open on demand and work offline.

![Quick guide showing the planned use at 09:55 and expiry at 10:00](docs/images/manager-native-guide.png)

</details>

- **Refresh schedule** (F5) checks the list without using a reset. While paused, **Check status** can clear a temporary error. Automatic use stays off until you choose **Start automatic use**.
- **Pause automatic use** stops new requests. If a request was already sent, check **Details** for its result.
- **X** hides the window in the tray. Scheduled tasks keep running even if you exit the manager. Reopen it from Start.

**Notifications** — Scheduling, the 30-minute sync, temporary clock or connection errors, recovery and successful use stay quiet. When the window is hidden or minimized, a failed or unconfirmed reset can trigger one silent alert per reservation. A blocking error that needs attention can alert once per 24 hours while the manager stays running.

<details>
<summary>Windows · A pause failed</summary>

If you select **Pause automatic use** in the tray and automatic use stays on, the manager requests one silent alert. The tray menu keeps the status and a retry action available even if you miss the alert.

![A failed pause with automatic use still on](docs/images/manager-native-pause-failed.png)

</details>

<details>
<summary>Windows · A reservation needs attention or sync is late</summary>

When **No reservation** appears with **Automatic on**, the manager checks every 30 minutes. Choose **Refresh schedule** to check now.

![Automatic use is on with no reservation and a 30-minute check interval](docs/images/manager-native-empty.png)

**Check reservation** means the Windows task for this reset is missing or disabled. Choose **Pause automatic use**, then check setup before restarting. Restoring the app file alone leaves the task unchanged. If a pause fails and automatic use stays on, try the highlighted pause button again. Press F5 to finish any pending cleanup.

![Missing reset task with Pause automatic use highlighted](docs/images/manager-native-check.png)

**Reservation cleared** means the reset left the Codex list before the manager sent a request. Check your Codex history to see whether it was used. If another reset is scheduled, its time takes priority.

![A cleared reservation after the reset left the Codex list](docs/images/manager-native-removed.png)

**Another reset expires sooner** means the manager has put the existing reservation on hold. Choose **Refresh schedule** (F5) to check the list again. A valid reservation can keep its time even when it is too late to make a new one. If the deadline passes first, the reset may go unused.

![Reservation on hold with the original time and a prompt to refresh the list](docs/images/manager-native-earlier-hold.png)

**Waiting for previous expiry** shows when the manager will reassess the previous reset. It checks the list every 30 minutes. If a reset was never scheduled and leaves the list, a different reset may become eligible sooner. An uncertain earlier request still blocks a retry.

![Previous expiry time and the interval between checks](docs/images/manager-native-previous.png)

**Automatic use on hold** can mean a previous reset reappeared. To prevent a duplicate attempt, the manager does not automatically schedule that reset again. Check your Codex history.

![Automatic use on hold with a reminder to check reset history](docs/images/manager-native-reappeared.png)

**Sync delayed** appears when the last successful sync was at least an hour ago. The manager allows 30 minutes after sign-in or wake for the next check. This message keeps your reservation in place and adds no notification. Choose **Refresh schedule** (F5) to check now.

![Delayed sync with the last successful check and refresh shortcut](docs/images/manager-native-delayed.png)

</details>

<details>
<summary>Windows · Reservation status, pause and logs</summary>

**Too late to schedule** means you should check whether manual use is still available in Codex. A new reservation needs 18 minutes 45 seconds before expiry on Windows or 15 minutes 45 seconds on Linux. This message adds no notification.

![Time remaining and a suggestion to check manual use in Codex](docs/images/manager-native-short-lead.png)

**Check your reset history** means a request may already have succeeded. Check Codex before taking further action. A restarted task cannot resend a request once dispatch may have begun. If the previous reset expired and disappeared from the list, the manager can show **Too late to schedule** for a different reset while keeping the earlier result in **Details**.

![Unconfirmed result with a reminder to check reset history](docs/images/manager-native-uncertain.png)

If you paused after sending a request and the result is unconfirmed, check usage history in Codex before restarting automatic use.

![Paused manager with an unconfirmed result and a reminder to check usage history](docs/images/manager-native-paused-uncertain.png)

When the CLI changes, the manager checks the replacement signature, account, reset and scheduled task again. If verification succeeds before the first request, an existing reservation can keep its time even when it is too late to create a new one. Failed verification blocks use.

Windows can start the task once a minute from 8 minutes 45 seconds to 45 seconds before expiry, up to nine starts. It skips overlapping starts. If the first clock check fails, the manager retries within a time limit. It sends requests only after verifying the time, starting five minutes before expiry and stopping 15 seconds before expiry. A late sign-in or a prolonged outage can still prevent use.

**On hold** means the reservation cannot run even though its time is still visible. Check the indicated sign-in or CLI issue and press **Refresh schedule**. **Reservation kept** means a transient sync issue left the reservation in place.

![Reservation on hold until sign-in is checked](docs/images/manager-native-hold.png)

When **Reservation cleanup pending** appears, automatic use is already off. The next sync retries cleanup. Choose **Finish cleanup** (F5) to retry immediately.

![Automatic use paused while reservation cleanup is pending](docs/images/manager-native-cleanup.png)

When no reservation is pending, the last result and the current sync status appear separately. A failed reset and a delayed sync can both be visible. Press F5 to check the schedule.

![A previous reset failed and the current sync is delayed](docs/images/manager-native-result.png)

The manager uses the Windows title bar and a monochrome reset clock icon. When paused, choose **Start automatic use** to check for a new reservation.

![Paused manager with Check status and Start automatic use](docs/images/manager-native-paused.png)

Open **Details** to see the last successful sync, the last result and any error code. The panel respects the Windows animation setting. On a short screen, use the wheel, Page Up, Page Down or Tab to reach the lower buttons. If scrolling hides the focused button, focus moves to a visible button.

![Expanded schedule details with the last successful sync and result](docs/images/manager-native-details.png)

**Open log folder** shows local logs. The manager keeps up to 90 days and 2 MB (2,000,000 bytes) across its logs, including older Windows logs. If a file is locked, the manager limits the writable logs first and checks the combined size again on the next write after the lock clears. Reservation files and installation backups are separate.

</details>

## Updating Windows

Choose **Exit UI** in the tray, open the [new EXE][exe] and select **Update**. Leave automatic use on to keep a compatible reservation. Check the scheduled time afterward. After an interrupted update, setup uses the saved hashes of both versions to verify the files during recovery.

<details>
<summary>Repairing the sync task and recovering from interrupted updates</summary>

If a sync failed, try **Refresh schedule** before exiting. If the native installation's `ManagerSync` task is missing or disabled, setup explains what **Update** will restore. It verifies the installed runner, account, CLI and reservation and preserves your automatic-use setting. A changed command or a missing reservation task blocks the update.

![Missing sync task warning in the manager even when there is no reservation](docs/images/manager-native-sync-missing.png)

![Setup offering to restore a missing sync task during an update](docs/images/manager-native-repair.png)

- If the reservation task is missing too, choose **Pause automatic use** in the installed app and retry cleanup with F5 if needed. Cleanup requires confirmed absence and proof that no request was sent. Turn automatic use back on after updating.
- If the installed app file is missing, check for antivirus quarantine first. Restoration requires **the same SHA-256 as the file you installed**. A different build cannot replace it during repair.

![Setup offering to restore a missing app file from a matching installer](docs/images/manager-native-runner.png)

**Restore app file** restores only the missing executable. **Existing enabled tasks can run as soon as the file returns.** If the sync task is missing or disabled, reopen setup afterward and choose **Update**. Setup keeps local copies of the current and previous builds for recovery.

![Restoring the executable while leaving a missing sync task unchanged](docs/images/manager-native-file-only.png)

If setup was interrupted, choose **Check recovery**. This checks the backup without changing settings or scheduled tasks. Choose **Restore** and confirm only if the displayed reservation matches your previous schedule. [Recovery guide](native/README.md#upgrade-and-recovery)

![Windows setup offering Check recovery after an interrupted update](docs/images/manager-native-recovery.png)

If a time check fails, the manager shows whether it kept the reservation. Expand **Details** to see the last successful sync and the error code.

![Existing reservation and last successful sync after a time check failed](docs/images/manager-native-time.png)

**Checking the CLI and installation**

- Even without a reservation, the window can flag a missing or disabled sync task. Open setup and review **Update**. If the task could not be read, check again first. Checking status keeps automatic use paused.
- If the CLI signature cannot be verified, check the official npm package and installation path. For a path length warning, use the default npm location and shorten long parent paths. A failed signature check blocks use.
- On very short screens, the top of Details scrolls too. Use Tab or Shift+Tab to reach every button. Press F1 for help with the current state.
- In PowerShell, run `.\CodexResetManager-x64.exe storage | ConvertFrom-Json` to see how many runner files are installed and how much space they use. `reclaimableBytes` estimates the size of recognized older builds with no known references. It is `null` if the manager cannot verify the estimate. This command never deletes files.

![CLI path troubleshooting while a reservation remains scheduled](docs/images/manager-native-cli.png)

![CLI signature warning with instructions to check the path and digital signature](docs/images/manager-native-signature.png)

</details>

## Linux

<details>
<summary>Installation and updates with systemd</summary>

Use a logged-in systemd session with a synchronized clock, CPython 3.11+ outside a virtual environment, and a signed-in global npm installation of Codex CLI 0.144.1+. WSL and user lingering aren't supported. For a custom npm prefix, setup saves the selected global install location for both the command-line wrapper and the background service.

Use **npm 11.12.0 or later** with attestation support. Check with `npm --version`. If setup cannot install its temporary verification copy, check npm registry access and free space in the temporary directory.

If setup stops after a change to `XDG_DATA_HOME`, compare the requested and existing paths in the message. Use the suggested `--install-root` only when the service and wrapper agree on the existing installation. Check any reservation associated with a different installation before proceeding.

If a systemd query times out, the manager keeps the reservation. While it can still run, `status --json` shows `verifying` in `reservationStatus`. When a timer fires during a check, the manager reads the timer and service again. If verification fails or the cutoff passes, it sends no request.

The manager retries a temporary refusal from the user bus twice. Permission errors or changed task definitions block use.

`reservationStatus` shows `cancelling` while a paused job finishes, and the scheduled use time disappears. If the manager cannot verify a reservation in an older installation, pause it from that installation first. A service that has already started can keep running after its timer stops.

While the guard waits for a result, status can show `pending` and `lastResultProvisional: true`. You can see a final result before the next sync. If a previously handled reset reappears, automatic use is blocked. When a sync confirms its absence, a valid successor keeps its original ID and time.

**If verification failed before sending**, the manager can schedule another reset after the original expires and disappears, once the account, CLI and inactive units pass verification. If the task, account or inventory check failed, fix the cause with the original account and run `~/.local/bin/codex-reset-manager enable` yourself. A reset with an uncertain result stays protected from resubmission.

If you pause or the reservation changes during setup, the installer stops and preserves the new state. If setup and rollback both lose contact with systemd, the manager keeps the reservation details and pauses automatic use. Restore the user session and rerun `sh setup-linux.sh` from the same source folder. Check `status` before using `enable` to resume.

Download and extract the [beta 13 source archive][source]. For a new installation, run these commands from the project folder without `sudo`.

```sh
sh setup-linux.sh
~/.local/bin/codex-reset-manager enable
~/.local/bin/codex-reset-manager status
```

Use `status` to check the reservation, local times and last result. Run `doctor` for diagnostics. Scripts can continue to use `status --json`. Scheduled syncs no longer print routine status reports to the journal. Errors still appear.

In beta 14 the first check is due about one minute after the timer starts. Further checks run every 30 minutes. With automatic use on, `doctor` also checks the sync timer and service. If the timer is missing or stopped, run `sh setup-linux.sh` again for the same installation.

If a sync holds the dispatch lock, the job waits within the remaining time and rechecks the reservation, account and runtime. When there is too little time to schedule a reset, `status --json` reports `INSUFFICIENT_LEAD_TIME` in `reservationReason`.

**Log retention** — The manager and individual jobs keep up to 90 days of JSONL logs, with a combined limit of 2 MB (2,000,000 bytes). Writes and scheduled syncs remove the oldest records first. This excludes reservations and the systemd journal. Copy any older logs you need outside the log folder before updating. Some new entries may be skipped if existing logs cannot be read or trimmed. If `doctor` reports missing entries, check disk space and log folder permissions.

To update, run `sh setup-linux.sh` from the new source folder. If the update would replace code pinned to an active reservation, setup stops and preserves the reservation. Wait for it to finish and retry. To cancel the current reservation, run `~/.local/bin/codex-reset-manager pause`. Once it returns successfully, no new request or retry can be sent while paused. Check `status` for the outcome of any request already sent.

**Python recovery** — If the old Python still works, use the suggested `--python-path` to keep the reservation. If that interpreter is missing or incompatible and setup offers recovery, `sh setup-linux.sh --pause-and-replace-python` **cancels the reservation and leaves automatic use paused**. If the request may have been sent, wait for expiry. A failed installation after the pause cannot restore the cancelled reservation. After setup, run `~/.local/bin/codex-reset-manager enable` to resume.

</details>

**Enable automation on only one computer per Codex account.** Stay signed in and online around the scheduled time.

If a scheduled reset leaves the list before dispatch, the manager checks for another eligible reset at the next sync or when you choose **Refresh schedule**. Check your Codex history to see whether the previous reset was used.

[release]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/tag/v3.0.0-beta.14
[source]: https://github.com/godxxy1229/codex-banked-reset-manager/archive/refs/tags/v3.0.0-beta.14.tar.gz
[exe]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.14/CodexResetManager-x64.exe
[checksums]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.14/SHA256SUMS.txt
