use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

pub const NAMES: [&str; 6] = [
    "System",
    "English",
    "한국어",
    "日本語",
    "简体中文",
    "繁體中文",
];
fn choose(tag: &str) -> usize {
    let tag = tag.to_ascii_lowercase();
    match tag.split('-').next() {
        Some("ko") => 1,
        Some("ja") => 2,
        Some("zh")
            if ["hant", "hk", "tw", "mo"]
                .iter()
                .any(|s| tag.split('-').any(|x| x == *s)) =>
        {
            4
        }
        Some("zh") => 3,
        _ => 0,
    }
}
pub fn language(n: usize) -> usize {
    if (1..NAMES.len()).contains(&n) {
        return n - 1;
    }
    let mut buf = [0; 1024];
    let mut len = buf.len() as u32;
    let mut count = 0;
    if unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len)
    } == 0
    {
        return 0;
    }
    choose(&String::from_utf16_lossy(
        &buf[..buf.iter().position(|x| *x == 0).unwrap_or(0)],
    ))
}
pub fn tr(l: usize, k: &str) -> &'static str {
    let row = match k {
        "pausedHint" => [
            "Your resets stay in your account.",
            "초기화 항목은 계정에 그대로 남아 있습니다.",
            "リセットはアカウントに残ります。",
            "重置次数将保留在账户中。",
            "重設次數將保留在帳戶中。",
        ],
        "resumeHint" => [
            "Start to check the schedule",
            "시작하면 예약을 확인합니다",
            "開始時に予約を確認します",
            "启动时检查预约",
            "啟動時檢查預約",
        ],
        "minutes" => [
            "5 min before",
            "만료 5분 전",
            "期限の5分前",
            "到期前 5 分钟",
            "到期前 5 分鐘",
        ],
        "statusCheck" => [
            "Check status",
            "상태 확인",
            "状態を確認",
            "检查状态",
            "檢查狀態",
        ],
        "attention" => [
            "Needs attention",
            "확인 필요",
            "要確認",
            "需要检查",
            "需要檢查",
        ],
        "errorCode" => [
            "Error code",
            "오류 코드",
            "エラーコード",
            "错误代码",
            "錯誤代碼",
        ],
        "trouble" => [
            "Open Details for the error code.",
            "상세 정보에서 오류 코드를 확인하세요.",
            "詳細でエラーコードを確認できます。",
            "在详情中查看错误代码。",
            "在詳細資料中查看錯誤代碼。",
        ],
        "trayNotice" => [
            "Hidden in the tray. Automatic use stays on.",
            "트레이로 숨겼습니다. 자동 사용은 계속됩니다.",
            "トレイに格納しました。自動使用は継続します。",
            "已隐藏到托盘，自动使用仍开启。",
            "已隱藏至系統匣，自動使用仍開啟。",
        ],
        "BLOCKED" => [
            "Check the schedule in Details",
            "상세 정보에서 예약 상태 확인",
            "詳細で予約状態を確認",
            "在详情中检查预约",
            "在詳細資料中檢查預約",
        ],
        "installer" => [
            "reset manager setup",
            "초기화 관리 앱 설치",
            "リセット管理の設定",
            "重置管理器安装",
            "重設管理員安裝",
        ],
        "last" => [
            "Last sync",
            "최근 동기화",
            "最終同期",
            "上次同步",
            "上次同步",
        ],
        "checkTip" => [
            "Checks your account and resets without using a reset. (F5)",
            "사용 한도를 초기화하지 않고 계정과 초기화 항목을 확인합니다. (F5)",
            "リセットを使用せず、アカウントとリセットを確認します。(F5)",
            "检查账号和重置，不会使用重置。(F5)",
            "檢查帳號和重設，不會使用重設。(F5)",
        ],
        "pending" => [
            "Use not yet confirmed",
            "사용 결과 미확인",
            "使用結果は未確認です",
            "使用结果尚未确认",
            "使用結果尚未確認",
        ],
        "title" => [
            "Usage resets",
            "사용 한도 초기화",
            "使用制限のリセット",
            "用量限额重置",
            "用量上限重設",
        ],
        "on" => [
            "Automatic on",
            "자동 사용 켜짐",
            "自動使用オン",
            "自动使用已开启",
            "自動使用已開啟",
        ],
        "off" => ["Paused", "일시정지", "一時停止中", "已暂停", "已暫停"],
        "pausedTitle" => [
            "Automatic use paused",
            "자동 사용 일시정지",
            "自動使用を一時停止中",
            "自动使用已暂停",
            "自動使用已暫停",
        ],
        "starting" => [
            "Starting automatic use",
            "자동 사용 시작 중",
            "自動使用を開始中",
            "正在启动自动使用",
            "正在啟動自動使用",
        ],
        "startHint" => [
            "Resets are only used at the scheduled time.",
            "예약된 시각에만 사용합니다.",
            "予約した時刻にのみ使用します。",
            "仅在预约时间使用。",
            "僅在預約時間使用。",
        ],
        "verifying" => [
            "Checking account and resets…",
            "계정 및 초기화 항목 확인 중…",
            "アカウントとリセットを確認中…",
            "正在检查账号和重置…",
            "正在檢查帳號和重設…",
        ],
        "registering" => [
            "Registering schedule…",
            "예약 등록 중…",
            "予約を登録中…",
            "正在注册预约…",
            "正在登錄預約…",
        ],
        "confirming" => [
            "Confirming schedule…",
            "최종 확인 중…",
            "予約を最終確認中…",
            "正在最终确认…",
            "正在最終確認…",
        ],
        "next" => [
            "Scheduled use",
            "사용 예정",
            "使用予定",
            "计划使用",
            "預定使用",
        ],
        "expires" => ["Expires", "만료", "有効期限", "到期", "到期"],
        "check" => [
            "Refresh schedule",
            "예약 새로고침",
            "予約を更新",
            "刷新预约",
            "重新整理預約",
        ],
        "checking" => [
            "Checking schedule…",
            "예약 확인 중…",
            "予約を確認中…",
            "正在检查预约…",
            "正在檢查預約…",
        ],
        "pause" => [
            "Pause automatic use",
            "자동 사용 일시정지",
            "自動使用を一時停止",
            "暂停自动使用",
            "暫停自動使用",
        ],
        "start" => [
            "Start automatic use",
            "자동 사용 시작",
            "自動使用を開始",
            "开始自动使用",
            "開始自動使用",
        ],
        "details" => ["Details", "상세 정보", "詳細", "详情", "詳細資料"],
        "hide" => ["Less", "접기", "閉じる", "收起", "收合"],
        "exit" => [
            "Exit UI",
            "관리창 종료",
            "画面を終了",
            "退出界面",
            "結束介面",
        ],
        "open" => [
            "Open manager",
            "관리창 열기",
            "画面を開く",
            "打开管理器",
            "開啟管理員",
        ],
        "logs" => [
            "Open log folder",
            "로그 폴더 열기",
            "ログフォルダーを開く",
            "打开日志文件夹",
            "開啟記錄資料夾",
        ],
        "doctor" => [
            "System diagnostics",
            "시스템 진단",
            "システム診断",
            "系统诊断",
            "系統診斷",
        ],
        "lang" => [
            "Display language",
            "표시 언어",
            "表示言語",
            "显示语言",
            "顯示語言",
        ],
        "system" => [
            "System",
            "시스템 설정",
            "システム設定",
            "系统设置",
            "系統設定",
        ],
        "time" => ["Clock", "시간", "時計", "时间", "時間"],
        "corrected" => [
            "Adjusted internally",
            "내부 보정",
            "内部補正",
            "内部校正",
            "內部校正",
        ],
        "synchronized" => ["Synchronized", "동기화됨", "同期済み", "已同步", "已同步"],
        "result" => [
            "Last result",
            "최근 결과",
            "前回の結果",
            "上次结果",
            "上次結果",
        ],
        "SUCCEEDED" => [
            "Reset used",
            "초기화 완료",
            "リセット済み",
            "重置成功",
            "重設成功",
        ],
        "NO_ACTION" => [
            "Nothing to reset",
            "초기화할 사용량 없음",
            "使用量なし",
            "无需重置",
            "無需重設",
        ],
        "INDETERMINATE" => [
            "Unconfirmed · no retry",
            "결과 불명 · 재시도 안 함",
            "結果不明・再試行なし",
            "结果未知 · 不再重试",
            "結果未知 · 不再重試",
        ],
        "FAILED" => ["Not completed", "처리 실패", "未完了", "未完成", "未完成"],
        "ok" => [
            "Checks passed",
            "검사 통과",
            "確認完了",
            "检查通过",
            "檢查通過",
        ],
        "ready" => ["Scheduled", "예약됨", "予約済み", "已预约", "已預約"],
        "waiting" => [
            "No reservation",
            "예약 없음",
            "予約なし",
            "暂无预约",
            "暫無預約",
        ],
        "auto" => [
            "Checks every 30 min",
            "30분마다 확인",
            "30分ごとに確認",
            "每 30 分钟检查",
            "每 30 分鐘檢查",
        ],
        "busy" => ["Checking…", "확인 중…", "確認中…", "检查中…", "檢查中…"],
        "retry" => ["Retry", "다시 확인", "再確認", "重试", "重試"],
        "install" => ["Install", "설치", "インストール", "安装", "安裝"],
        "update" => ["Update", "업데이트", "更新", "更新", "更新"],
        "setup" => [
            "Check Codex CLI and sign-in",
            "Codex CLI 및 로그인 확인",
            "Codex CLI とログインを確認",
            "检查 Codex CLI 和登录状态",
            "檢查 Codex CLI 與登入狀態",
        ],
        "new" => [
            "Starts paused · no admin required",
            "설치 후 일시정지 · 관리자 권한 불필요",
            "停止状態で開始・管理者権限不要",
            "初始暂停 · 无需管理员权限",
            "初始暫停 · 無需管理員權限",
        ],
        "keep" => [
            "Keeps your settings and reservation",
            "기존 설정과 예약 유지",
            "既存の設定と予約を維持",
            "保留设置和预约",
            "保留設定和預約",
        ],
        "help" => [
            "Codex setup",
            "Codex 설치 안내",
            "Codex の設定",
            "Codex 安装",
            "Codex 安裝",
        ],
        "cancel" => ["Cancel", "취소", "キャンセル", "取消", "取消"],
        "TIME" => [
            "Check network and clock",
            "인터넷 연결과 PC 시간을 확인하세요",
            "通信と時計を確認",
            "检查网络和时间",
            "檢查網路和時間",
        ],
        "LOGIN" | "ACCOUNT" => [
            "Check your Codex account",
            "Codex 로그인을 확인하세요",
            "Codex アカウントを確認",
            "检查 Codex 账户",
            "檢查 Codex 帳戶",
        ],
        "NO_CLI" | "CLI_VERSION" | "CLI_PATH" => [
            "Install Codex CLI via npm",
            "npm으로 Codex CLI 설치 필요",
            "npm で Codex CLI をインストール",
            "请用 npm 安装 Codex CLI",
            "請用 npm 安裝 Codex CLI",
        ],
        "CLOSE_UI" => [
            "Exit the old tray app first",
            "기존 트레이 앱부터 종료하세요",
            "旧アプリを終了してください",
            "请先退出旧版托盘应用",
            "請先結束舊版常駐程式",
        ],
        "BUSY" => [
            "Another check is running",
            "다른 작업 실행 중",
            "処理中です",
            "另一任务正在运行",
            "另一工作正在執行",
        ],
        "TIE" | "LIST" | "TARGET" => [
            "Check available resets",
            "사용 가능한 초기화 항목 확인",
            "リセットを確認",
            "检查可用重置",
            "檢查可用重設",
        ],
        "SIGNATURE" | "SCHEMA" | "CLI_CHANGED" => [
            "Check Codex CLI version",
            "Codex CLI 버전 확인",
            "Codex CLI の版を確認",
            "检查 Codex CLI 版本",
            "檢查 Codex CLI 版本",
        ],
        "RPC" | "LOST" => [
            "Check sign-in and connection",
            "로그인과 연결 확인",
            "ログインと接続を確認",
            "检查登录和连接",
            "檢查登入與連線",
        ],
        "DISARMED" | "SUPERSEDED_CLI" | "SUPERSEDED" => [
            "Reservation cleared",
            "예약 해제",
            "予約解除",
            "预约已取消",
            "已取消預約",
        ],
        "NOT_MIGRATABLE" => [
            "Wait for this reservation to finish",
            "현재 예약 완료 후 다시 시도하세요",
            "予約完了後に再試行",
            "请等待当前预约完成",
            "請等待目前預約完成",
        ],
        "MIGRATION" => [
            "Run recover before setup",
            "설치 전 recover 실행 필요",
            "先に recover を実行",
            "请先运行 recover",
            "請先執行 recover",
        ],
        "remove" => [
            "Uninstall app…",
            "앱 제거…",
            "アプリの削除…",
            "卸载应用…",
            "解除安裝應用程式…",
        ],
        "confirm" => [
            "Uninstall the manager?\n\nStops automatic use, requests cancellation of the active reservation and removes ManagerSync and the Start shortcut.\n\nHistory and installed files are kept.",
            "자동 사용 관리 앱을 제거할까요?\n\n자동 사용을 중지하고 활성 예약의 취소를 요청합니다. ManagerSync 예약 작업과 시작 메뉴 바로가기를 제거합니다.\n\n기록과 설치 파일은 유지됩니다.",
            "アプリを削除しますか？\n\n自動使用を停止し、予約の取り消しを要求します。ManagerSync とスタートのショートカットを削除します。\n\n履歴とインストールファイルは残ります。",
            "卸载管理器？\n\n停止自动使用，请求取消当前预约，移除 ManagerSync 和开始菜单快捷方式。\n\n保留历史记录和安装文件。",
            "解除安裝管理員？\n\n停止自動使用，要求取消目前預約，移除 ManagerSync 和開始功能表捷徑。\n\n保留記錄與安裝檔案。",
        ],
        _ => [
            "Needs attention",
            "확인 필요",
            "要確認",
            "需要检查",
            "需要檢查",
        ],
    };
    row[l]
}
#[test]
fn locales() {
    for (tag, n) in [
        ("ko-KR", 1),
        ("ja-JP", 2),
        ("zh-CN", 3),
        ("zh-TW", 4),
        ("zh-Hant", 4),
        ("de-DE", 0),
    ] {
        assert_eq!(choose(tag), n)
    }
}
