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
        "title" => [
            "Usage resets",
            "사용 한도 초기화",
            "使用制限のリセット",
            "用量限额重置",
            "用量上限重設",
        ],
        "on" => [
            "Automatic · On",
            "자동 사용 켜짐",
            "自動使用オン",
            "自动使用已开启",
            "自動使用已開啟",
        ],
        "off" => ["Paused", "일시정지", "一時停止中", "已暂停", "已暫停"],
        "next" => [
            "Scheduled use",
            "사용 예정",
            "使用予定",
            "计划使用",
            "預定使用",
        ],
        "expires" => ["Expires", "만료", "有効期限", "到期", "到期"],
        "minutes" => ["5 min", "5분", "5分", "5 分钟", "5 分鐘"],
        "check" => [
            "Check now",
            "지금 확인",
            "今すぐ確認",
            "立即检查",
            "立即檢查",
        ],
        "pause" => ["Pause", "일시정지", "一時停止", "暂停", "暫停"],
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
        "logs" => ["Logs", "기록", "ログ", "日志", "記錄"],
        "doctor" => ["Diagnostics", "진단", "診断", "诊断", "診斷"],
        "lang" => ["Language", "언어", "言語", "语言", "語言"],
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
        "last" => ["Last sync", "최근 확인", "最終確認", "上次检查", "上次檢查"],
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
        "installer" => [
            "Set up manager",
            "관리자 설치",
            "マネージャーの設定",
            "安装管理器",
            "安裝管理員",
        ],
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
            "네트워크와 시간 확인",
            "通信と時計を確認",
            "检查网络和时间",
            "檢查網路和時間",
        ],
        "LOGIN" | "ACCOUNT" => [
            "Check your Codex account",
            "Codex 계정 확인",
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
            "사용 가능한 초기화권 확인",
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
        "remove" => ["Uninstall", "제거", "削除", "卸载", "解除安裝"],
        "confirm" => [
            "Stop automation and remove the shortcut? History is kept.",
            "자동 사용을 중단하고 바로가기를 제거할까요? 기록은 유지됩니다.",
            "自動使用を停止し、ショートカットを削除しますか？履歴は残ります。",
            "停止自动使用并删除快捷方式？保留历史记录。",
            "停止自動使用並刪除捷徑？保留歷史記錄。",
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
