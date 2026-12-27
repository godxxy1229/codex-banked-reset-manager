# Windows native manager · v3.0.0-beta.14

The same x64 executable is the installer, manager, tray and scheduled guard.
The window is optional. There is no UI startup task, permanent Codex process,
WebView or idle animation loop. **Refresh schedule** reads local state, then
verifies the account, reset list, CLI and clock in a worker. It never redeems a
reset. Only the schema check is reused for an identical approved CLI and manager.
When creating a reservation, the worker uses one verified app-server session
for two fresh account and reset reads, before and after registration. It closes
the session when the check ends. The activity bar shows when a check is in
progress and stops animating while minimized or hidden. Pausing clears the
scheduled times and leaves the available reset in the account.
Windows manages the title bar, system menu, borders and caption buttons.
The executable embeds a monochrome reset clock icon in 11 sizes from 16 to 256 px.
Details expands or collapses over about 140 ms using the native window frame.
It switches immediately with animations disabled, high contrast or no DWM composition.
When space is limited, the lower part of Details scrolls. In a very short
work area the entire client area scrolls to keep focused actions visible. Use
the wheel, Page Up, Page Down or Tab. When scrolling moves a focused action
out of view, focus moves to a visible button. Enter and Space cannot activate
a hidden action. Setup and Details expose their text to screen readers.
When a client requests accessibility information, the status control uses
[MSAA direct annotation](https://learn.microsoft.com/en-us/windows/win32/winauto/using-direct-annotation)
to report a static text role. The Windows package check reads the role
and verifies the spoken status changes when the preview is paused.
Press F1 or select **Quick guide** in setup, Details or the tray to see how
automatic use works. The four examples are local. Only the **Codex setup**
link opens the browser. The guide never appears automatically.
F5 refreshes the schedule or runs a status check when paused. While a pause
is pending, F5 retries local cleanup without contacting Codex.
Closing the manager hides it in the tray. System language,
theme, high contrast and animation settings are respected.
The display language can be overridden (English, Korean, Japanese, simplified or traditional Chinese).

The tray keeps **Paused** visible after a successful check. If a pause fails,
the manager reads the policy again and shows whether automatic use is still on,
paused with a reservation to check, or unconfirmed. Selecting an existing
warning opens Details. When the window is hidden, a failed direct command
can request one silent alert. A final failed or uncertain reservation gets
at most one notice per job and outcome in this session, even if another
result intervenes. A visible window acknowledges the result silently.
The tray menu keeps the failure and retry
action visible. Routine checks and successful commands stay quiet.
Restoring the window also checks that the title bar is reachable. The tray
reuses a surviving icon after a display change.
At the cutoff, a local display timer replaces a stale schedule with an
unconfirmed result. Local time never authorizes a request. Details includes
the expiry date and preserves the original failure code when available.

An account or CLI problem can put a reservation **On hold**. The dimmed times
still identify the reservation. Transient sync failures keep the reservation.
If no reservation is shown, the compact view includes the most recent failed
or uncertain result. A background reader watches state, manifests (including
cancellations) and runners. It groups bursts for up to 120 ms. Log and backup
writes do not trigger revalidation. The guard still verifies before use.

The JSON field `reservationStatus` describes the current reservation separately
from `lastResult`. Its values are `NONE`, `SCHEDULED`, `BLOCKED`, `WINDOW_CLOSED`,
`PENDING`, `PAUSE_PENDING` and `PAUSED`. `SCHEDULED` is subject to live checks.
The compact view distinguishes a removed reservation, a returning item held
for review, and a delayed sync. Removal alone cannot establish usage. The
delay hint appears after two missed 30-minute intervals with a known last
success. Login and resume allow another interval. Delays do not trigger a
notification. A current reservation keeps its scheduled time visible.
The status command and window check the named sync and reset tasks for an
active reservation. With automatic use enabled and no reservation, the
manager checks the named sync task alone. A missing or disabled sync task
points to setup. An unreadable task calls for another check. The optional `syncState` and `consumeState` fields report
`ready`, `disabled`, `missing` or `unknown`. A missing or disabled reset task
shows **Check reservation**. Pause automatic use and check setup before
starting it again. A file-only restore leaves the scheduler unchanged.
After sync confirms a missing or disabled reset task, it records
`CONSUME_MISSING` or `CONSUME_DISABLED`. Turning a task back on by hand does
not clear that hold. If registration fails during verification, the manager
keeps its link to the task until it can verify that cleanup is safe.
A failed pause leaves the pause action highlighted while automatic use is
still on. F5 can finish pending cleanup without enrolling a new reset.

A newly discovered earlier reset may leave too little time to schedule
either reset afresh. In this case `EARLIER_TOO_LATE` keeps the existing task
on hold. F5 requests a fresh check. The guard still verifies the account,
the earliest eligible reset, consent and the deadline immediately before use.
No additional timer or background polling is needed.

A pending write and a final unconfirmed result share the same durable safety
rule. `lastResultProvisional` distinguishes them for display. A new result
can be associated with its reservation through `lastResultJobId`. Check the
account history after a final unconfirmed result. The manager requests a
silent notice only when hidden or minimized. A successful **Check status**
can clear a transient error from a failed first start and leaves the app
paused. The command-line `doctor` only reads state.

Pause waits up to 10 seconds for a concurrent controller. Sync releases this
lock during remote inspection and checks for intervening changes on return.
The guard checks consent under the same lock immediately before writing a
request. A successful pause blocks new writes. A request already written
can still finish, and waiting for its response does not block Pause. When
`pausePending` is true, the next scheduled sync retries offline cleanup.
An unverifiable task stays bound for inspection. If the reservation task
or its entire folder is confirmed missing, a direct **Pause** or manual
cleanup can retire the unsent job, including a verified PREPARED record left
by interrupted registration. A background sync cannot authorize this.
Check why an executable was removed before restoring it. **Restore app file**
requires the recorded SHA-256 and restores only the missing file. Local
backups retain the current and previous builds. Before reporting a successful
switch, setup checks the reservation again by name and in the task list.
Removal verifies the sync task is gone with both reads. Existing enabled tasks may
run again as soon as the file is restored. This operation does not create,
enable or repair any task. Reopen setup for a separate update or task repair.
New update backups record both executable digests before switching tasks.
Restoration requires matching copies, policy, task actions and reservation
history. Older backups cannot identify a missing target by its digest.

## Timing and recovery

When an available reset was seen too late to schedule, the compact view and
tray explain the timing issue without a new notification. JSON preserves
`reservationStatus` and reports `INSUFFICIENT_LEAD_TIME` in `reservationReason`.
If a skipped item disappears before expiry, a verified sync can reserve its
successor only when no prior job or unresolved request prevents it. Its
record is kept so a returning item still stops automatic use. If a previous
item must expire first, `WAITING_FOR_PREVIOUS` and
`reservationReasonExpiresAtUtc` explain the wait. The display uses
the last observed inventory. Check the usage history first if the result is
unconfirmed. A new reservation needs 18 min 45 s on Windows or 15 min 45 s
on Linux before expiry.

During setup and sync, the Windows manager checks older pre-dispatch
removals that a pause in beta 12 could leave without a policy reference.
A matching account, manifest filename, task, target, schedule and terminal
record restore the missing ID to the quarantine list. A later change of
expiry cannot authorize that ID again. Existing records keep their original
restrictions. No additional history scan runs on a normal sync.

An existing Windows reservation keeps its task ID and trigger when a CLI
update replaces the old executable. The manager must verify the replacement
package, signature, schema, account, earliest reset, clock and scheduled
commands. It blocks use while the new binding is committed. After an
interruption, refresh the schedule before trying setup again. A running
guard can retry transient reads before committing a replacement. It permits
one verified switch before the first request. If a change was partially
committed, repair it before scheduling again. A request locks the CLI choice
for that run.

An older unconfirmed outcome remains in Details. The current timing hint
can appear alongside it only when the old reset has expired, was observed
absent and can be distinguished from the current reset.

On Linux a timed-out systemd query preserves the existing reservation.
The manager retries an unambiguous, temporary user bus connection failure
twice. Partial responses and changed units block use. After a pre-dispatch
CLI failure, the manager can move on to another reset once the original has
expired and disappeared, the account and CLI validate, and the old units
are verified inactive. A pre-dispatch task contract failure additionally
requires a manual `codex-reset-manager enable` after correcting the cause.
The status becomes `verifying` while the reservation can still run.
The guard rechecks the timer, service and process identity before proceeding.
An actual mismatch still blocks dispatch. With no successful verification
before the cutoff, no request is sent.

The Linux installer checks the service, wrapper, policy and any surviving
timer before choosing an installation root. Empty XDG variables use their
defaults. If these locations disagree, resolve the original installation
before updating. An active reservation retains its pinned guard until it
finishes or the user cancels it. Stopped jobs that failed account, inventory
or task checks before sending require an explicit `enable` after correction,
expiry, verified absence and verification of the original account and units.

The Linux installer stages bootstrap in a private directory. Before applying
changes it reacquires the locks and compares policy, reservation, files and
timer state. A concurrent pause cancels the update. An unreachable user bus
cannot establish whether a timer is missing. If Python changed after a
pre-dispatch failure, only a stopped, verifiable job can retain a digest
of its old command. The manager checks the previous service and wrapper
before replacement and never runs the retired interpreter for this check.
If both verification and rollback lose contact with systemd, setup keeps the
reservation reference and pauses automatic use. Reconnect the user bus and
rerun setup. An automatic sync or `enable` cannot clear the recovery record.
After verification, run `enable` only when ready. If Python replacement was
interrupted, rerun setup with the original options and
`--pause-and-replace-python` to finish cancelling that same reservation.

Linux serializes pause with the final consent check and the request write
through `state/consume.lock`. A server reply can arrive after pause. The
next status check includes the actual result. A timer that fires between
two unit queries is checked once more before deciding whether it changed.
The two short user-bus retries have their own counter within the original
deadline.

- A Windows task can start every minute from 8 min 45 s to 45 s before expiry,
  up to nine starts. Windows ignores overlapping starts. Reopening a task
  after an interruption only works while its manifest is still armed and
  all live checks pass. Setup recognizes the old single trigger for migration
  and rollback. The new guard requires the repeating trigger. To return to
  beta.7, pause and finish cleaning up the current reservation first.
- The first request is allowed at five minutes before expiry. All sends stop
  15 seconds before expiry. Temporary clock and read failures back off for
  2, 5, 10, 20 and up to 30 seconds, with shorter delays near the cutoff.
  The first verified clock reading anchors a monotonic deadline capped at
  690 seconds from launch, including up to 180 seconds of clock correction.
  A retry cannot extend that deadline. After an explicit nothingToReset, one
  adjacent slot may reuse the connection for up to 20 seconds from opening.
  Each slot rechecks account, target, executable, consent and time. The
  connection must still be younger than 20 seconds at the final write check.
  Before the first verified reading, a fast system clock may extend the
  wait for verification. The verified send window remains unchanged.
  Clock diagnostics contain bounded reason codes without raw command output.
- The guard saves an unconfirmed state before sending. A new process cannot
  retry a recorded send. Only the same run may reuse its request key after
  a lost response, with at most two replays. If all replies explicitly say
  there is nothing to reset, a later read failure does not imply a lost send.
  Details retains the reason when further checks stopped early. On both
  platforms, only the exact supported timeout error can authorize a replay
  after an RPC error. Any additional error field or unknown result stops
  replay. Linux checks the approved executable again before reconnecting.
- Linux waits for a busy dispatch lock and checks the reservation again
  after acquiring it. A transient failure before the first request retries
  with delays of 1, 2, 4, 8 and up to 15 seconds. The cutoff and a monotonic
  540-second limit bound the wait. The user timer still fires only once.

The manager records successful and confirmed pre-send removals before
releasing the old reservation. If a handled ID reappears, it blocks dispatch
even when its expiration changed. A fresh, complete inventory must establish
absence before scheduling can continue. Incomplete responses cannot prove
absence. Both parsers run the fixtures in `tests/credit_contract.json`.

The first Windows attempt reuses the history verification from preparation.
The last check and checks on retries still read fresh data. Both platforms
recheck consent, the CLI and time at the write boundary. A proven local
refusal before the first byte is distinct from an ambiguous write. The
two replay delays of 2 and 4 seconds run from the preceding response or
failure, including any time spent rechecking the clock.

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

The transport tests run `tests/fake_app_server.py` using `py -3.13` or the
Python executable specified in `CODEX_RESET_TEST_PYTHON`. The installed app
does not require Python. Optional COM tests include `scheduler_rollback`,
`retire_before_selecting_successor`, `windows_task_stays_verifiable_after_disabling`,
`windows_file_only_repair`, `interrupted_updates` and
`windows_plans_every_start_before_the_cutoff`. Run each with `cargo test --locked <test_name> -- --ignored`. Each creates and
removes an isolated Task Scheduler folder and uses a temporary directory.
On a signed-in desktop, `cargo test --locked tasks::repeat_probe::retry_after_exit -- --ignored --exact --nocapture`
also waits for two actual starts of a harmless test binary, about 70 seconds.
Preview uses sample data in the system language. Pause and Start switch
between sample states in memory. No account or scheduled task is accessed.
The Windows SDK resource compiler (`rc.exe`) must be on PATH or under the
Windows SDK installation directory for the x64 build.
On an interactive desktop with composition enabled and high contrast off,
`cargo test --locked windows_preview -- --ignored --nocapture` checks the
standard frame, icon dimensions, localized buttons and DPI scaling. It measures
100 detail toggles, tests keyboard focus and all 20 localized guide pages,
and exports sample PNGs under `target/ui-review/system/`.
To package an unsigned Windows build with local paths remapped, run
`pwsh -File .\native\package.ps1` from the repository root. The EXE
and SHA256SUMS.txt are written to `dist/`. Packaging links the MSVC runtime
statically and rejects references to redistributable runtime DLLs.
Packaging reads Cargo's executable artifact for the chosen target directory,
compares the packaged SHA-256 to it and checks `--version` against the package
metadata. The application manifest opts in to long paths. The CLI check
covers a path longer than 260 UTF-16 code units in addition to the default path.

The Windows 11 ARM64 CI job downloads that same x64 artifact. It checks the
checksum, process architecture, preview controls, and CLI discovery against
unsigned placeholders. On a clean Windows 10 or 11 x64 test image, run
`pwsh -File tests/ci_windows_arm.ps1 -HostArchitecture X64` for a baseline.
The x64 check reads the PE type and checks the running process with
[IsWow64Process](https://learn.microsoft.com/en-us/windows/win32/api/wow64apiset/nf-wow64apiset-iswow64process).
It can identify an older x64 host even without
[IsWow64Process2](https://learn.microsoft.com/en-us/windows/win32/api/wow64apiset/nf-wow64apiset-iswow64process2).
The emulation check still requires the [Windows 11 machine information API](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/ns-processthreadsapi-process_machine_information).
For release qualification record the OS build, check the signed CLI, try
Details at 125% and 200%, and run the isolated recovery tests on that image.
A passing Windows 11 check does not certify Windows 10.
Add `-MeasureDetails` for a one-minute check of the packaged EXE on an
isolated desktop. It compares GDI and USER counts after 20 and 220 toggles.
Each Windows runner also runs `tests/ci_signed_cli.ps1 -Version All` with
its platform packages for 0.144.1, 0.178.0 and 0.180.0. The test verifies a pinned npm digest, PE architecture and OpenAI
signature, then calls `check-cli` to check the version and reset schema in a
temporary profile. A second empty profile tests initialization with the
verified CLI. Empty and single-credit lists are synthetic. No sign-in is
required. On x64, `-Architecture arm64
-InspectOnly` checks the package without executing the ARM64 CLI.
On non-PR runs a separate Windows ARM64 job verifies the checksum of an x64
test binary from the same workflow run and runs the nine isolated COM tests.
That test binary is excluded from release packages. The Windows 11 ARM64
workflow also executes all three signed x64 CLI versions under emulation.
The release-candidate job checks the original artifact ID, workflow run,
file list and SHA-256 after the platform jobs succeed. It does not publish.

To compare scheduler reads, run
`cargo test --locked --release tasks::lookup_tests::benchmark_inventory -- --ignored --nocapture`.
The benchmark uses triggerless tasks in a temporary folder. It reports
median and p95 timings for full and selective XML reads, with and without
active tasks. The locked scan includes manifest reads and excludes CLI time.
It compares the original full scan, the selective XML scan and the current
active-task check. With at least 64 scheduler entries the latter can inspect
manifest history concurrently. Every check reads current data.

The Python implementation remains available for systemd Linux and legacy
Windows installations. Run the platform-aware suite with
`python -B tests/ci_python_suite.py`. The CI workflow lists skipped checks,
including the interactive Windows preview. With a disposable, non-root Linux
login and a working systemd user manager, run the extra runtime-only tests with
`RUN_SYSTEMD_SESSION_TESTS=1 python3 -B tests/ci_python_suite.py --module test_linux_systemd_session --systemd-session available`.
These create temporary timers with unique names and use stub services.
CI adds `--require-systemd 5` and requires the missing-Python service test
to run. A skipped required check blocks packaging.

Linux CI includes CPython 3.11 and 3.14 on x64 and ARM64. The separate
online release check pairs CPython 3.11 with npm 11.12.0 and CPython 3.14
with npm 12.2.3 under Node.js 24 on both architectures. For example,
run `python3 -I -B tests/ci_linux_cli.py --arch arm64 --npm 11.12.0` as a
non-root user. This verifies the same three CLI versions as Windows in
disposable prefixes. Each version needs room for the package, the independent
verification copy and both caches. No sign-in or scheduled task is used.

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
& $app storage | ConvertFrom-Json
# Only if reservationStatus is SCHEDULED:
& $app run --manifest $p.currentJob.manifestPath | Out-String
```

The read-only `storage` command counts runner executables and bytes. It
estimates `reclaimableBytes` only for archived packages matching known
published digests. It excludes active and backup builds, referenced files,
hard links and running copies. Unverifiable history or task state can yield
`null` with an `unavailableReason`. No background scan or deletion occurs.

The manager caps individual reservation manifests at 256 KiB. Larger
manifests block automatic use for review. The limit does not truncate
backups or policies. The combined application logs retain up to 90 days
and 2,000,000 bytes. Scheduler journals and reservation history are separate.

The commands above never consume a reset. Other installed commands: `ui`,
`enable`, `pause`, `check`, `sync --scheduled`, and `uninstall`.
Only the dedicated, enabled and running reservation task may dispatch a live request.
If another process holds the dispatch or manifest lock at startup, the live
guard waits without holding either lock, until the cutoff or at most 510 seconds.
It rechecks the current reservation and policy before continuing. This wait
cannot replay a request from an earlier process.
Before the first request, transient clock, connection or listing failures
can restart the checks after 2, 5, 10, 20 and 30 seconds. The cutoff, pause
and migration checks still apply. A sharing violation during file replacement
can delay a write by about a second. When persisting a final outcome fails,
the guard retries the save alone. An unresolved post-send record remains
indeterminate across restarts.
Keep your account, Codex home and npm installation accessible to the interactive user.
Do not share local state files or backups.

## Upgrade and recovery

- The tray stays quiet during scheduling, routine
  sync, recovery and successful use. While hidden or minimized, the manager
  requests silent alerts for failed or unconfirmed use and blocking errors
  that require attention. Each blocking error code can alert once per 24 hours
  per running manager. Open **Details** for status, including transient errors.
- Exit the old UI from the tray before updating. Close does not exit it.
  If a previous sync failed, try **Refresh schedule** before exiting.
  When a native installation has a missing or disabled ManagerSync task,
  open the downloaded EXE and review the repair message. **Update** verifies
  the existing runner, account, CLI and outstanding reservation first.
  It preserves the automatic-use setting. Altered task commands and missing
  reservation tasks are rejected. An interrupted repair requires beta.9 or
  newer to restore a previously disabled or missing task accurately.
  A Python managed v3 reservation is adopted only after checking its binding,
  clock, pinned CLI, trigger margin and complete account inventory. Older or
  uncertain jobs must finish or be resolved with the existing manager first.
- The new policy (v2) and manifest (v4) pin a content-addressed executable.
  Installation updates the same scheduled tasks in place; logon and 30-minute
  sync remain separate from consumption. Sign out, sleep and offline time can
  cause a missed reset. No reset is guaranteed.
- Installation snapshots the affected tasks, policy, shortcut and active job in
  `%LOCALAPPDATA%\CodexResetCredit\backups`. On failure it attempts rollback.
  If setup was interrupted and `state\migration.json` remains, exit the tray
  app and open the new EXE. Choose **Check recovery** to inspect the backup
  without changing settings or tasks. For a reservation, this also checks the
  CLI, account, available resets and clock. Review the scheduled time in the
  confirmation and choose **Restore** only if it matches. Check status again.
  The command-line equivalents are `recover --check` and `recover`. The latter
  applies immediately after validation. If the reservation is too close to
  expiry, check again after expiry. Once verified expired and absent from the
  account, **Restore settings only** clears the expired reservation and restores
  the prior installation with automatic use paused. Run setup again to update.
  On the command line, only when `recover --check` reports `settingsOnly: true`,
  use `recover --settings-only --confirm <token>` with that preview's token.
  Ordinary recovery never falls back to this mode. Both paths stop for a running
  task, a changed or cancelled reservation or signs of dispatch.
  Preserve the backup and do not re-arm a job by hand if checks fail.
  Beta 6 and later record file hashes at backup time. Earlier snapshots can only be
  checked for consistency and changes since preview.
- **Details → Uninstall app…** asks for confirmation, then pauses future use and removes ManagerSync and the
  shortcut. A live dispatch is never forcibly terminated. Retry after it exits
  if busy. Disabled task records, binaries, settings and history remain on disk.
- **Details → Open log folder** opens the local logs. The app appends events
  to `logs/native.jsonl`. Each write prunes events older than 90 days, then
  removes the oldest records above a shared 2 MB (2,000,000 bytes) limit.
  This covers native, legacy manager and per-job JSONL logs in the Windows log
  folder. If a file is locked, maintenance still limits the other logs.
  The next successful write after unlock reapplies the combined cap.
  Policy, reservations and installation backups are separate.
  Time or connection failures may clear on the next check. A lost response
  is never retried by a new process.

## 한국어 복구 안내

예약, 일반 동기화, 복구, 사용 성공 시 알림이 뜨지 않습니다.
창을 숨기거나 최소화한 동안 처리 실패, 결과 불명, 조치가 필요한 오류만 소리 없이 알립니다.
백그라운드에서 발생한 같은 차단 오류는 앱이 실행 중인 동안 24시간에 한 번만 알립니다.
트레이에서 직접 누른 일시정지가 실패하면 무음으로 한 번 알립니다. 메뉴에서
자동 사용 상태를 확인한 뒤 다시 시도하세요. 일시적인 오류를 포함한
상태는 **상세 정보**에서 확인하세요.

예약 작업이 사라져 업데이트가 중단되면 기존 앱에서 **자동 사용 일시정지**를 누르세요.
예약 정리가 남았다면 F5로 재시도하세요. 전송 전 상태와 작업 부재가 확인된 경우에만
이를 정리합니다. 설치된 실행 파일이 사라졌다면 삭제 또는 격리 원인을 먼저 확인하세요.
설치할 때 사용한 파일과 해시가 같은 실행 파일에서만 복구할 수 있습니다.

기존 트레이 앱의 **관리창 종료**를 선택한 뒤 새 EXE를 실행하세요. 설치 중 중단되어
`state\migration.json`이 남았다면 새 설치창의 **복구 점검**을 누르세요.
설정과 예약을 변경하지 않고 백업을 검사합니다. 예약이 있으면 계정, 사용 가능한 항목,
CLI와 시간도 확인합니다. **복구**를 누른 뒤 확인창에서 기존 사용 예정 시각을 확인하고
일치할 때만 진행하세요. 완료 후 예약을 다시 확인하세요. 명령줄에서 `recover --check`는
점검만 수행하고 `recover`는 검사를 통과하면 즉시 복구합니다. 베타 6부터는 백업 시점의
파일 해시도 검증합니다. 이전 백업은 내부 정보의 일치 여부와 점검 후 변경 여부를 확인합니다.
작업 실행 중이거나 취소·전송 흔적이 있는 경우, 시간이 부족한 경우에는 복구가 차단됩니다.
백업을 보관하고 과거 예약을 임의로 복원하지 마세요.

**상세 정보 → 앱 제거…**는 확인 후 자동 사용을 중지하고 ManagerSync와
바로가기를 제거하며, 기록과 설치 파일은 보존합니다. **로그 폴더 열기**에서 확인할 수
있는 `logs/native.jsonl`과 이전 Windows 관리 앱의 로그는 새 기록을 쓸 때마다
최근 90일분만 보관합니다. 합계가 2MB(2,000,000바이트)를 넘으면 오래된 기록부터
정리합니다. 잠긴 로그가 있으면 접근할 수 있는 파일부터 정리하고, 잠금이 풀린 뒤
다음 기록 때 전체 한도를 다시 적용합니다. 설정, 예약 정보 및 설치 백업은 유지합니다.
