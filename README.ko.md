# Codex 사용 한도 초기화 관리자

Codex에 저장된 [사용 한도 초기화 항목(banked reset)](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex)을 **만료 약 5분 전**에 자동으로 사용합니다.

**Usage limit resets**에서 가장 먼저 만료되는 항목을 예약합니다. 새로 구매하지 않습니다.

[Windows x64 다운로드 · v3.0.0-beta.6][release] · [English](README.md)

**베타 6의 새 기능** — Windows 업데이트가 중단되면 [백업과 예약 상태를 점검](native/README.md#한국어-복구-안내)한 뒤 복구할 수 있습니다. Codex CLI를 찾지 못하거나 경로·버전에 문제가 있을 때는 원인별 해결 방법을 안내합니다.

![10시 만료 항목을 9시 55분에 사용하도록 예약한 Windows 관리창 예시](docs/images/manager-native-ko.png)

## Windows 10/11 (x64)

1. Codex CLI 0.144.1 이상을 npm 기본 경로에 전역 설치한 뒤 로그인합니다.
2. [`CodexResetManager-x64.exe`][exe]를 받습니다. 서명되지 않은 베타이므로 실행 전에 파일의 SHA-256을 [`SHA256SUMS.txt`][checksums]와 대조하세요.
3. **설치 → 자동 사용 시작**을 누릅니다. **사용 예정**에 시각이 표시되면 예약된 상태입니다.

- **예약 새로고침**(F5)은 사용 한도를 초기화하지 않고 예약을 확인합니다. 일시정지 중에는 **상태 확인**으로 바뀌며, 자동 사용은 꺼진 상태로 유지됩니다.
- **자동 사용 일시정지**는 예약만 취소합니다. 초기화 항목은 계정에 남습니다.
- **X**를 누르면 창이 트레이로 숨겨집니다. 관리창을 종료해도 예약 작업은 계속되며, 시작 메뉴에서 다시 열 수 있습니다.

**알림** — 예약, 30분 주기 동기화, 일시적인 시간·통신 오류, 정상 복구, 사용 성공 시에는 알림이 뜨지 않습니다. 창을 숨기거나 최소화한 동안 처리 실패, 결과 불명, 자동 사용을 막는 문제만 소리 없이 알립니다. 같은 차단 오류는 관리창이 실행 중인 동안 24시간에 한 번만 알립니다. 현재 상태는 **상세 정보**에서 확인하세요.

<details>
<summary>Windows · 일시정지, 상세 정보 및 로그 보기</summary>

Windows 기본 제목 표시줄과 무채색 초기화 시계 아이콘을 사용합니다. 일시정지 상태에서 **자동 사용 시작**을 누르면 예약할 항목을 확인합니다.

![상태 확인과 자동 사용 시작 버튼이 있는 일시정지 화면](docs/images/manager-native-paused-ko.png)

**상세 정보**를 펼치면 마지막으로 동기화에 성공한 시각과 처리 결과, 오류가 발생한 경우에는 오류 코드도 확인할 수 있습니다. 펼침·접기 효과는 Windows 애니메이션 설정을 따릅니다.

![마지막으로 동기화에 성공한 시각과 결과를 보여주는 상세 정보 화면](docs/images/manager-native-details-ko.png)

**로그 폴더 열기**에서 기록을 확인할 수 있습니다. 새 로그를 쓸 때마다 90일이 지난 기록을 정리하고, 이전 Windows 관리 앱의 로그까지 합쳐 2MB가 넘으면 오래된 기록부터 삭제합니다. 예약 정보와 설치 백업은 별도로 보관합니다.

</details>

## Windows 업데이트

트레이에서 **관리창 종료**를 누른 뒤 새 EXE를 실행하고 **업데이트**를 선택하세요. 기존 예약을 유지하려면 자동 사용을 켜 둔 상태로 진행하고, 업데이트 후 사용 예정 시각을 확인하세요.

<details>
<summary>업데이트 중단 시 복구와 오류 해결 방법</summary>

설치가 중단되면 **복구 점검**을 누르세요. 설정과 예약 작업을 변경하지 않고 백업 상태를 확인합니다. **복구**를 누른 뒤 확인창에 표시된 사용 예정 시각이 기존 예약과 일치할 때만 진행하세요. [자세한 복구 안내](native/README.md#한국어-복구-안내)

![업데이트가 중단된 뒤 복구 점검 버튼이 표시된 설치창](docs/images/manager-native-recovery-ko.png)

시간 확인에 실패하면 기존 예약이 유지되는지 알려 줍니다. **상세 정보**를 펼치면 마지막으로 동기화에 성공한 시각과 오류 코드를 볼 수 있습니다.

![시간 확인 실패 후에도 기존 예약과 동기화 성공 시각이 표시된 화면](docs/images/manager-native-time-ko.png)

Codex CLI 오류가 발생하면 설치 여부, 경로, 버전에 따라 화면에 표시되는 안내를 따라 주세요.

![기존 예약과 함께 Codex CLI 실행 경로 확인 방법을 표시한 화면](docs/images/manager-native-cli-ko.png)

</details>

## Linux

<details>
<summary>systemd 환경에서 설치 및 업데이트</summary>

시스템 시간 동기화와 systemd 사용자 세션이 필요합니다. 가상 환경이 아닌 CPython 3.11 이상을 사용하고, npm으로 전역 설치한 Codex CLI 0.144.1 이상에 로그인하세요. WSL과 사용자 lingering은 지원하지 않습니다.

**베타 6 검증 범위** — x64와 ARM64를 에뮬레이션한 Ubuntu 24.04.5 LTS 가상 머신에서 Python 3.12.3과 systemd 255.4로 검사했습니다. 두 환경의 임시 npm 경로에서 공식 Codex CLI 0.144.1 실행 파일의 버전과 해시를 확인했습니다. 실제 사용자 세션에서는 임시 타이머와 모의 서비스로 예약·일시정지·재시작을 시험했습니다. 설치기는 진행 중인 동기화가 끝날 때까지 기다린 뒤 업데이트합니다. ARM64 실기기와 로그인 계정의 실제 사용 요청은 검증하지 않았습니다.

[베타 6 소스 압축 파일][source]을 받아 압축을 풉니다. 처음 설치할 때는 프로젝트 폴더에서 `sudo` 없이 다음 명령을 실행하세요.

```sh
sh setup-linux.sh
~/.local/bin/codex-reset-manager enable
~/.local/bin/codex-reset-manager status
```

`status`에서 예약 상태와 시각, 최근 처리 결과를 확인하세요. 점검이 필요하면 `doctor`를 실행하세요. 스크립트에서는 `status --json`을 그대로 사용할 수 있습니다. 정기 동기화가 정상적으로 끝나면 상태 문구를 저널에 반복 출력하지 않습니다. 오류는 계속 표시됩니다.

**로그 보관 기준** — 관리 앱과 개별 예약의 JSONL 로그를 합쳐 최근 90일, 최대 2MB(2,000,000바이트)까지 보관합니다. 기록을 추가할 때와 정기 동기화 때 오래된 항목부터 정리합니다. 예약 파일과 systemd 저널은 이 한도에 포함되지 않습니다. 더 오래 보관할 기록은 업데이트 전에 로그 폴더 밖으로 복사하세요.

업데이트하려면 새 소스 폴더에서 `sh setup-linux.sh`를 실행하세요. 기존 예약 때문에 업데이트가 중단되면 예약이 끝난 뒤 다시 실행하세요. 자동 사용을 중지하고 현재 예약을 취소하려면 `~/.local/bin/codex-reset-manager pause`를 실행하세요.

</details>

**Codex 계정당 한 대의 PC에서만 자동 사용을 켜세요.** 예약 시각에는 로그인과 인터넷 연결을 유지하세요.

예약한 항목을 미리 직접 사용하면 30분마다 또는 **예약 새로고침**을 누를 때 목록에서 사라진 것을 확인하고 다음 사용 가능한 항목을 예약합니다.

[release]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/tag/v3.0.0-beta.6
[source]: https://github.com/godxxy1229/codex-banked-reset-manager/archive/refs/tags/v3.0.0-beta.6.tar.gz
[exe]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.6/CodexResetManager-x64.exe
[checksums]: https://github.com/godxxy1229/codex-banked-reset-manager/releases/download/v3.0.0-beta.6/SHA256SUMS.txt
