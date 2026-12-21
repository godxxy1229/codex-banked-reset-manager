# Windows native manager · v3.0.0-beta.5

The same x64 executable is the installer, manager, tray and scheduled guard.
The window is optional. There is no UI startup task, permanent Codex process,
WebView or idle animation loop. **Refresh schedule** reads local state, then
verifies the account, reset list, CLI and clock in a worker. It never redeems a
reset. Only the schema check is reused for an identical approved CLI and manager.
When creating a reservation, the worker uses one verified app-server session
for two fresh account and reset reads, before and after registration. It closes
the session when the check ends. The activity bar shows work, not a percentage,
and stops animating while minimized or hidden. Pausing clears the scheduled
times; it does not delete an available reset from the account.
Windows manages the title bar, system menu, borders and caption buttons.
The executable embeds a monochrome reset clock icon in 11 sizes from 16 to 256 px.
Details expands or collapses over about 140 ms using the native window frame.
It switches immediately with animations disabled, high contrast or no DWM composition.
F5 refreshes the schedule or runs a status check when paused.
Closing the manager hides it in the tray. System language,
theme, high contrast and animation settings are respected.
The display language can be overridden (English, Korean, Japanese, simplified or traditional Chinese).

## Build and test

From the repository root on x64 Windows with a recent stable MSVC Rust toolchain,
the Windows SDK and Visual Studio C++ build tools:

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
.\target\release\codex-reset-manager.exe preview
```

The transport tests use the Python launcher and Python 3.13 to run
`tests/fake_app_server.py`. Neither is required by the installed app.
The optional COM tests `scheduler_rollback` and `retire_before_selecting_successor`
run with `cargo test --locked <test_name> -- --ignored`. Each creates and
removes an isolated Task Scheduler folder and uses a temporary directory.
Preview uses sample data in the system language. Pause and Start switch
between sample states in memory. No account or scheduled task is accessed.
The Windows SDK resource compiler (`rc.exe`) must be on PATH or under the
Windows SDK installation directory for the x64 build.
On an interactive desktop with composition enabled and high contrast off,
`cargo test --locked windows_preview -- --ignored --nocapture` checks the
standard frame, icon dimensions, localized buttons and DPI scaling. It measures
100 detail toggles and exports sample PNGs under `target/ui-review/system/`.
To package an unsigned Windows build with local paths remapped, run
`pwsh -File .\native\package.ps1` from the repository root. The EXE
and SHA256SUMS.txt are written to `dist/`.

The Python implementation remains available for systemd Linux and legacy
Windows installations. Run its tests with
`python -B -m unittest discover -s tests`.

## Installation and commands

Compare the downloaded EXE with the release checksum before running it.
The checksum checks file integrity, not publisher identity. The beta is not
code-signed. No elevation, automatic CLI installation or clock changes are needed.
Open the EXE and use Install or Update. Setup checks the signed native CLI
under the default global npm path, app-server schema, signed-in account, resets
and time. New installations start paused.

For scripting, PowerShell can capture the output of this windowless application:

```powershell
.\CodexResetManager-x64.exe preflight | Out-String
# Once installed, use the pinned copy:
$root = Join-Path $env:LOCALAPPDATA 'CodexResetCredit'
$p = Get-Content -Raw "$root\state\policy.json" | ConvertFrom-Json
$app = Join-Path $root "runners\CodexResetManager-$($p.nativeSha256).exe"
& $app status --json | Out-String
& $app doctor | Out-String
# Only if status shows ARMED:
& $app run --manifest $p.currentJob.manifestPath | Out-String
```

The commands above never consume a reset. Other installed commands: `ui`,
`enable`, `pause`, `check`, `sync --scheduled`, and `uninstall`.
Only the dedicated, enabled and running one-shot task may dispatch a live request.
Keep your account, Codex home and npm installation accessible to the interactive user.
Do not share local state files or backups.

## Upgrade and recovery

- In beta 5, the tray stays quiet during scheduling, routine
  sync, recovery and successful use. While hidden or minimized, the manager
  requests silent alerts for failed or unconfirmed use and blocking errors
  that require attention. Each blocking error code can alert once per 24 hours
  per running manager. Open **Details** for status, including transient errors.
- Exit the old UI from the tray before updating. Close does not exit it.
  A Python managed v3 reservation is adopted only after checking its binding,
  clock, pinned CLI, trigger margin and complete account inventory. Older or
  uncertain jobs must finish or be resolved with the existing manager first.
- The new policy (v2) and manifest (v4) pin a content-addressed executable.
  Installation updates the same scheduled tasks in place; logon and 30-minute
  sync remain separate from consumption. Sign out, sleep and offline time can
  cause a missed reset. No reset is guaranteed.
- Installation snapshots the affected tasks, policy, shortcut and active job in
  `%LOCALAPPDATA%\CodexResetCredit\backups`. On failure it attempts rollback.
  If interrupted while `state\migration.json` exists, close all manager windows,
  run `.\CodexResetManager-x64.exe recover | Out-String` and recheck status.
  Do not restore an old snapshot after dispatch or run the legacy installer on
  top of a native installation.
- **Details → Uninstall app…** asks for confirmation, then pauses future use and removes ManagerSync and the
  shortcut. A live dispatch is never forcibly terminated. Retry after it exits
  if busy. Disabled task records, binaries, settings and history remain on disk.
- **Details → Open log folder** opens the local logs. The app appends events
  to `logs/native.jsonl`. Each write prunes events older than 90 days, then
  removes the oldest records above a shared 2 MB (2,000,000 bytes) limit.
  This covers native, legacy manager and per-job JSONL logs in the Windows log
  folder. Policy, reservations and installation backups are separate.
  Time or connection failures may clear on the next check. A lost response
  is never retried by a new process.

## 한국어 복구 안내

베타 5에서는 예약, 일반 동기화, 복구, 사용 성공 시 알림이 뜨지 않습니다.
창을 숨기거나 최소화한 동안 처리 실패, 결과 불명, 조치가 필요한 오류만 소리 없이 알립니다.
같은 차단 오류는 앱이 실행 중인 동안 24시간에 한 번만 알립니다. 일시적인 오류를 포함한
상태는 **상세 정보**에서 확인하세요.

기존 트레이 앱의 **관리창 종료**를 선택한 뒤 새 EXE를 실행하세요. 설치 중 중단되어
`state\migration.json`이 남았다면 관리창을 모두 종료하고 다운로드 폴더에서
`.\CodexResetManager-x64.exe recover | Out-String`을 실행하세요. 이전 상태로
돌아간 뒤 예약을 다시 확인하세요. 이미 사용 요청을 보낸 뒤에는 과거 예약을 임의로
복원하지 마세요. **상세 정보 → 앱 제거…**는 확인 후 자동 사용을 중지하고 ManagerSync와
바로가기를 제거하며, 기록과 설치 파일은 보존합니다. **로그 폴더 열기**에서 확인할 수
있는 `logs/native.jsonl`과 이전 Windows 관리 앱의 로그는 새 기록을 쓸 때마다
최근 90일분만 보관합니다. 합계가 2MB(2,000,000바이트)를 넘으면 오래된 기록부터
정리합니다. 설정, 예약 정보 및 설치 백업은 정리하지 않습니다.
