# Codex 사용 한도 초기화 관리자

Codex에 저장된 [사용 한도 초기화 항목(banked reset)](https://help.openai.com/en/articles/20001498-how-resets-work-in-codex)을 **만료 약 5분 전**에 자동으로 사용합니다.

**Usage limit resets**에서 가장 먼저 만료되는 항목을 예약합니다. 새로 구매하지 않습니다.

[Windows 베타 다운로드][release] · [English](README.md)

![10시 만료 항목을 9시 55분에 사용하도록 예약한 Windows 관리창 예시](docs/images/manager-native-ko.png)

## Windows 10/11 (x64)

1. Codex CLI 0.144.1 이상을 npm 기본 경로에 전역 설치한 뒤 로그인합니다.
2. [`CodexResetManager-x64.exe`][release]를 받습니다. 서명되지 않은 베타이므로 실행 전에 파일의 SHA-256을 `SHA256SUMS.txt`와 대조하세요.
3. **설치 → 자동 사용 시작**을 누릅니다. **사용 예정**에 시각이 표시되면 예약된 상태입니다.

- **예약 새로고침**은 사용 한도를 초기화하지 않고 예약을 확인합니다.
- **자동 사용 일시정지**는 예약만 취소합니다. 초기화 항목은 계정에 남습니다.
- **X**를 눌러 창을 닫아도 자동 사용은 계속됩니다. 시작 메뉴에서 다시 열 수 있습니다.

업데이트할 때는 트레이에서 **관리창 종료**를 누른 뒤 새 EXE를 실행하세요. [업데이트 및 복구 안내](native/README.md#한국어-복구-안내)

<details>
<summary>Linux (systemd, 명령줄)</summary>

시스템 시간 동기화와 systemd 사용자 세션이 필요합니다. 가상 환경이 아닌 CPython 3.11 이상을 사용하고, npm으로 전역 설치한 Codex CLI 0.144.1 이상에 로그인하세요. WSL과 사용자 lingering은 지원하지 않습니다.

프로젝트 폴더에서 `sudo` 없이 실행합니다.

```sh
sh setup-linux.sh
~/.local/bin/codex-reset-manager enable
~/.local/bin/codex-reset-manager status --json
```

중지하려면 `~/.local/bin/codex-reset-manager pause`를 실행하세요. 기존 예약 때문에 업데이트가 중단되면 예약이 끝날 때까지 기다리거나, 일시정지 후 설치하고 다시 `enable`을 실행하세요.

</details>

**Codex 계정당 한 대의 PC에서만 자동 사용을 켜세요.** 예약 시각에는 로그인과 인터넷 연결을 유지하세요.

예약한 항목을 미리 직접 사용하면 30분마다 또는 **예약 새로고침**을 누를 때 목록에서 사라진 것을 확인하고 다음 사용 가능한 항목을 예약합니다.

[release]: https://github.com/godxxy1229/codex-usage-limit-auto-reset/releases/tag/v3.0.0-beta.3
