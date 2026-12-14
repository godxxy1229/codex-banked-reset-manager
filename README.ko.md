# Codex 사용 한도 초기화 관리자

OpenAI Codex의 사용 한도 초기화를 **만료 약 5분 전**에 자동으로 실행합니다. Windows에서는 작은 Rust 앱으로, Linux에서는 Python과 systemd로 동작합니다.

ChatGPT에서는 **Usage limit resets**, 이전 글에서는 **Codex reset credits**라고 부릅니다. 계정에 있는 초기화 항목만 예약하며 추가 한도를 만들지 않습니다.

[English](README.md) · [Windows 베타 다운로드](https://github.com/godxxy1229/codex-usage-limit-auto-reset/releases/tag/v3.0.0-beta.2)

![자동 사용과 예정 시각이 표시된 Windows 관리창](docs/images/manager-native-ko.png)

*실제 Windows 관리창에 예시 데이터를 표시한 화면입니다.*

## 빠른 시작 — Windows 10/11 x64

1. 전역 npm으로 설치한 Codex CLI 0.144.1 이상에 로그인합니다. 기본 npm 설치 경로를 사용하세요.
2. [릴리스](https://github.com/godxxy1229/codex-usage-limit-auto-reset/releases/tag/v3.0.0-beta.2)의 `CodexResetManager-x64.exe`를 받습니다. 서명되지 않은 베타이므로 함께 제공한 SHA-256을 대조하세요.
3. 파일을 열고 **설치 → 자동 사용 시작**을 선택합니다. **자동 사용 켜짐**은 설정이며 실제 예약은 **사용 예정** 시각으로 확인합니다.

Python, PowerShell 7, 관리자 권한은 필요 없습니다. 시작 메뉴에서 **Codex Usage Limit Reset Manager**를 열고 **상세 정보 → 표시 언어**에서 언어를 바꿀 수 있습니다.

**예약 새로고침**은 사용 한도를 초기화하지 않고 일정을 확인합니다. 확인 중에는 진행 표시줄이 나타납니다. 일시정지하면 예약만 취소되고 초기화 항목은 계정에 남습니다. 창을 닫으면 트레이로 숨겨집니다.

기존 사용자는 트레이에서 **관리창 종료** 후 새 EXE로 업데이트하세요. 활성 예약이 있으면 계정·대상·일정이 일치하고 작업 시작까지 10분 이상 남아야 이전합니다. 설치 중단 시 [복구 안내](native/README.md)를 참조하세요. 이전 후에는 기존 Python용 `setup.cmd`를 실행하지 마세요.

## 빠른 시작 — Linux

Linux 지원은 의도적으로 작고 headless 방식입니다. native systemd Linux를 대상으로 하며 Ubuntu 24.04 LTS를 기준 플랫폼으로 사용하고, Rocky Linux 9.5 x86-64에서도 실기 검증했습니다. WSL, 비-systemd 배포판, standalone Codex 설치, Linux GUI/tray, root 서비스 및 user lingering은 지원하지 않습니다. 로그아웃 후 작업이 계속되지 않도록 systemd lingering이 이미 켜진 사용자 계정에서는 설치를 거부합니다.

요구 사항:

- 시간이 동기화된, 로그인 중인 systemd 사용자 세션
- 가상 환경이 아닌 정식 릴리스·일반 GIL 기반 CPython 3.11 이상
- x86-64 또는 ARM64 Linux에 전역 **npm**으로 설치한 Codex CLI `0.144.1` 이상
- Codex CLI에 로그인된 계정

`sudo` 없이 일반 사용자로 설치합니다.

```sh
chmod +x setup-linux.sh
./setup-linux.sh
~/.local/bin/codex-reset-manager status --json
~/.local/bin/codex-reset-manager enable
```

새 Linux 설치는 일시정지 상태로 시작합니다. `~/.local/bin`이 다음 로그인 전까지 현재 shell의 `PATH`에 반영되지 않을 수 있으므로 설치 직후에는 wrapper의 전체 경로를 사용합니다. 설치기는 읽기 전용 npm 서명/provenance 검사를 수행하고 content-addressed runtime을 `~/.local/share/codex-usage-limit-auto-reset`에 저장하며, `~/.local/bin`에 명령을 설치하고 `systemd --user` unit만 등록합니다. 확인된 `CODEX_HOME`, npm launcher 및 결정적인 실행 `PATH`는 unit과 wrapper에 모두 고정되며, 재설치할 때 `--codex-home /absolute/path` 또는 `--npm-path /absolute/path/to/npm`을 지정하지 않으면 기존 pin을 유지합니다. 설치본을 갱신하려면 `setup-linux.sh`를 다시 실행합니다. 선택된 Python 및 Node.js/npm 설치를 이동하거나 제거하지 마십시오.

## 작동 방식

`ManagerSync`는 Windows 로그인 시 또는 Linux user manager 시작 약 1분 후에 실행되며 이후 30분마다 실행됩니다. 계정, 시계, Codex CLI, 전체 사용 한도 초기화 목록을 확인하고 예약을 최대 하나로 유지하지만, 해당 초기화를 직접 사용하지는 않습니다.

예약 작업은 **만료 약 5분 전**에 선택한 항목만 사용합니다. 새 Windows 작업은 8분 45초 전(Linux는 5분 45초 전)에 시작해 대기하며, 마지막 15초에는 새 요청을 보내지 않습니다. 주기 확인과 등록 여유 10분을 고려하면 Windows는 최소 49분, Linux는 46분에 시계 오차와 처리 지연을 더한 여유가 필요합니다.

### 확인에 실패할 때

Windows는 동기화된 시스템 시계를 우선 사용합니다. 미동기화 상태에서는 `time.windows.com`과 `time.cloudflare.com`을 조회합니다. 두 서버 모두 왕복 지연 1초 이하, 서로의 오차 1초 이하, PC와의 오차 ±3분 이내여야 합니다. **내부 보정**는 프로그램 안에서만 시각을 보정한다는 뜻입니다. Linux는 기존처럼 OS 동기화가 필요합니다.

일시적인 시간·연결 오류에는 검증된 예약을 유지할 수 있으며, 사용 직전에 다시 확인합니다. **예약 새로고침**을 누르거나 로그인 상태에서 다음 30분 주기 확인을 기다리세요. `status --json`과 `doctor`는 읽기 전용 진단입니다. 구버전이라면 기존 설치본을 삭제하지 않고 설치기를 다시 실행하세요.

전역 Codex CLI가 변경되면 `ManagerSync`가 버전, 플랫폼별 신뢰 정보, 필요한 app-server 계약, 계정, 전체 사용 한도 초기화 목록을 읽기 전용으로 자동 재검증합니다. Windows는 Authenticode를 확인하고 Linux는 npm registry 서명, GitHub provenance 및 native 실행 파일 해시를 확인합니다. 검증된 CLI 업데이트만 후속 예약에 승인합니다.

## 알아둘 점

- **X**는 관리창을 알림 영역으로 숨깁니다. **관리창 종료**는 창과 tray 아이콘만 종료합니다. 둘 다 자동 사용을 일시정지하지 않으며 시작 메뉴 바로가기로 다시 열 수 있습니다.
- **일시정지** 또는 `pause` 명령은 자동운영을 멈추고 활성 예약에 취소 표시를 남기며 다음 예약을 막습니다.
- 작업은 현재 사용자가 로그인한 동안에만 실행됩니다. Windows one-shot 작업은 `WakeToRun`을 유지하지만 Linux timer는 PC를 깨우지 않습니다. Linux의 persistent timer는 user manager가 살아 있는 동안 절전 복귀 후 따라잡을 수 있으며, cutoff가 지난 경우 guard가 계속 실행을 거부합니다.
- Linux에는 관리창이나 tray 아이콘이 없습니다. `codex-reset-manager status --json`, `enable`, `pause`, `sync --scheduled`, `doctor`를 사용합니다.
- 같은 Codex 계정의 자동 사용을 여러 PC에서 동시에 켜지 마십시오. 각 설치가 같은 사용 한도 초기화를 두고 경쟁할 수 있습니다.

## 안전 원칙

- 계정 조회와 사용 한도 초기화 항목의 사용은 Codex CLI가 제공하는 로컬 app-server만 이용합니다.
- Policy, 로그, UI, 알림은 원본 내부 credit ID, 이메일 주소, token, 멱등 키를 저장하거나 표시하지 않습니다.
- 불완전하거나 모호한 정보, 계정 변경, 시계 문제, 비호환 CLI, 변경된 계약은 fail-closed 처리합니다.
- 각 사용 한도 초기화는 미리 선택한 exact internal ID에 고정됩니다. 불명 결과는 해당 항목이 만료되어 목록에서 사라질 때까지 장벽으로 남으며, controller가 추측하거나 더 늦은 항목으로 넘어가지 않습니다.

[Windows 빌드·검사·복구 방법](native/README.md)
