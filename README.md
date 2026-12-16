# Codex Usage Limit Reset Manager

Automatically use your [Codex banked reset](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex) **about 5 minutes before it expires**.

If you have several under **Usage limit resets**, the manager schedules the one that expires first. It never buys a reset.

[Download Windows beta][release] · [Korean](README.ko.md)

![Windows manager showing a sample reset scheduled for 09:55, five minutes before expiry](docs/images/manager-native.png)

## Windows 10/11 (x64)

1. Install Codex CLI 0.144.1+ globally with npm in the default location, then sign in.
2. Download [`CodexResetManager-x64.exe`][release]. This beta is unsigned, so check its SHA-256 against `SHA256SUMS.txt` before running it.
3. Choose **Install → Start automatic use**. A time under **Scheduled use** confirms your reservation.

- **Refresh schedule** checks without using a reset.
- **Pause automatic use** cancels the reservation, not the reset.
- **X** hides the window. Automation continues. Reopen the manager from Start.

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

[release]: https://github.com/godxxy1229/codex-usage-limit-auto-reset/releases/tag/v3.0.0-beta.3
