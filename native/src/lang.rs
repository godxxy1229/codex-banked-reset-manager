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
            "When on, tries 5 min before expiry",
            "켜면 만료 약 5분 전 사용 시도",
            "開始後は期限の約5分前に使用を試行",
            "开启后会在到期前约 5 分钟尝试使用",
            "開啟後會在到期前約 5 分鐘嘗試使用",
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
            "Last successful sync",
            "마지막 성공 동기화",
            "前回の同期成功",
            "上次成功同步",
            "上次成功同步",
        ],
        "never" => [
            "No successful sync yet",
            "성공한 동기화 없음",
            "同期成功の記録なし",
            "尚无成功同步",
            "尚無成功同步",
        ],
        "unknown" => ["Not verified", "확인 안 됨", "未確認", "未验证", "未驗證"],
        "TIME_KEPT" => [
            "Reservation kept · check clock",
            "기존 예약 유지 · 시간 확인 필요",
            "予約は維持・時計を確認",
            "预约保留 · 请检查时间",
            "預約保留 · 請檢查時間",
        ],
        "checkTip" => [
            "Checks your account and resets without using a reset. (F5)",
            "사용 한도를 초기화하지 않고 계정과 초기화 항목을 확인합니다. (F5)",
            "リセットを使用せず、アカウントとリセットを確認します。(F5)",
            "检查账号和重置，不会使用重置。(F5)",
            "檢查帳號和重設，不會使用重設。(F5)",
        ],
        "INSUFFICIENT_LEAD_TIME" => [
            "Too late to schedule",
            "예약할 시간이 부족합니다",
            "予約に必要な時間が足りません",
            "剩余时间不足，无法预约",
            "剩餘時間不足，無法預約",
        ],
        "manualCheck" => [
            "Check manual use in Codex",
            "Codex에서 직접 사용 가능한지 확인하세요",
            "Codex で手動使用できるか確認してください",
            "请在 Codex 中确认能否手动使用",
            "請在 Codex 中確認能否手動使用",
        ],
        "checkHistory" => [
            "Check your reset history",
            "초기화 내역을 확인하세요",
            "リセット履歴を確認してください",
            "请检查重置记录",
            "請檢查重設紀錄",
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
        "onHold" => ["On hold", "실행 보류", "実行保留中", "暂缓执行", "暫緩執行"],
        "kept" => [
            "Reservation kept",
            "기존 예약 유지",
            "予約を維持",
            "预约保留",
            "預約保留",
        ],
        "pausing" => [
            "Pausing…",
            "일시정지 요청 중…",
            "一時停止を要求中…",
            "正在请求暂停…",
            "正在要求暫停…",
        ],
        "PAUSE_PENDING" => [
            "Automatic use off · cleanup pending",
            "자동 사용 꺼짐 · 예약 정리 대기",
            "自動使用オフ・予約の整理待ち",
            "自动使用已关闭 · 等待清理预约",
            "自動使用已關閉 · 等待清理預約",
        ],
        "finishPause" => [
            "Finish cleanup",
            "예약 정리",
            "予約を整理",
            "清理预约",
            "清理預約",
        ],
        "cleanupTitle" => [
            "Reservation cleanup pending",
            "예약 정리 대기 중",
            "予約の整理待ち",
            "等待清理预约",
            "等待清理預約",
        ],
        "cleanupHint" => [
            "The next sync will retry automatically.",
            "다음 동기화 때 자동으로 다시 시도합니다.",
            "次の同期で自動的に再試行します。",
            "下次同步时会自动重试。",
            "下次同步時會自動重試。",
        ],
        "pauseFailed" => [
            "Pause failed · still on",
            "일시정지 실패 · 자동 사용 켜짐",
            "一時停止に失敗・自動使用オン",
            "暂停失败 · 自动使用仍开启",
            "暫停失敗 · 自動使用仍開啟",
        ],
        "pauseFailedNotice" => [
            "Could not pause. Automatic use is still on.",
            "일시정지하지 못했습니다. 자동 사용이 켜져 있습니다.",
            "一時停止できませんでした。自動使用はオンのままです。",
            "暂停失败。自动使用仍处于开启状态。",
            "暫停失敗。自動使用仍處於開啟狀態。",
        ],
        "checkFailed" => [
            "Check failed",
            "확인 실패",
            "確認に失敗",
            "检查失败",
            "檢查失敗",
        ],
        "startFailed" => [
            "Could not start automatic use",
            "자동 사용 시작 실패",
            "自動使用の開始に失敗",
            "开启自动使用失败",
            "開啟自動使用失敗",
        ],
        "retryAction" => ["Retry", "다시 시도", "再試行", "重试", "重試"],
        "pausePartial" => [
            "Paused · check reservation",
            "일시정지 · 예약 확인 필요",
            "一時停止中・予約を確認",
            "已暂停 · 请检查预约",
            "已暫停 · 請檢查預約",
        ],
        "pauseUnknown" => [
            "Pause not confirmed",
            "일시정지 여부 확인 필요",
            "一時停止を確認できません",
            "无法确认是否已暂停",
            "無法確認是否已暫停",
        ],
        "elapsed" => [
            "Reservation window ended",
            "예약 시각이 지났습니다",
            "予約時間を過ぎました",
            "预约时间已过",
            "預約時間已過",
        ],
        "clockCheck" => [
            "Check reservation time",
            "예약 시각 확인 필요",
            "予約時刻を確認",
            "请检查预约时间",
            "請檢查預約時間",
        ],
        "MISSED" => [
            "Window ended · use unknown",
            "예약 시각 지남 · 사용 여부 미확인",
            "予約時間経過・使用未確認",
            "预约时间已过 · 使用情况未确认",
            "預約時間已過 · 使用情況未確認",
        ],
        "removed" => [
            "No longer listed",
            "목록에서 사라짐",
            "一覧から消失",
            "已不在列表中",
            "已不在清單中",
        ],
        "cutoff" => [
            "Window ended",
            "사용 시간 종료",
            "受付時間終了",
            "使用时间已过",
            "使用時間已過",
        ],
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
        "notUsed" => [
            "Reset not used",
            "초기화 미사용",
            "未使用",
            "未使用重置",
            "未使用重設",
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
        "guide" => ["Quick guide", "사용 안내", "使い方", "使用指南", "使用指南"],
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
        "NO_CLI" => [
            "Codex CLI not found",
            "Codex CLI를 찾을 수 없습니다",
            "Codex CLI が見つかりません",
            "找不到 Codex CLI",
            "找不到 Codex CLI",
        ],
        "CLI_VERSION" => [
            "Codex CLI version not supported",
            "지원하지 않는 Codex CLI 버전",
            "未対応の Codex CLI バージョン",
            "Codex CLI 版本不受支持",
            "Codex CLI 版本不受支援",
        ],
        "NO_CLI.next" => [
            "Install with npm i -g @openai/codex, then retry.",
            "npm i -g @openai/codex로 설치한 뒤 다시 확인하세요.",
            "npm i -g @openai/codex で導入して再確認",
            "运行 npm i -g @openai/codex 安装后重试。",
            "執行 npm i -g @openai/codex 安裝後重試。",
        ],
        "CLI_VERSION.next" => [
            "Update with npm i -g @openai/codex@latest, then retry.",
            "npm i -g @openai/codex@latest로 정식 버전을 설치하세요.",
            "npm i -g @openai/codex@latest で安定版に更新",
            "运行 npm i -g @openai/codex@latest 更新到正式版。",
            "執行 npm i -g @openai/codex@latest 更新為正式版。",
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
        "RPC" | "RPC_REJECTED" | "LOST" => [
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
        "repairRunnerTitle" => [
            "Missing app file can be restored",
            "누락된 실행 파일을 복구할 수 있습니다",
            "見つからない実行ファイルを復元できます",
            "可以恢复缺失的程序文件",
            "可以還原遺失的程式檔案",
        ],
        "repairRunner" => [
            "Update to reinstall the verified original file.",
            "업데이트하면 확인된 원본 파일을 다시 설치합니다.",
            "更新時に確認済みの元のファイルを復元します。",
            "更新将重新安装已验证的原始文件。",
            "更新將重新安裝已驗證的原始檔案。",
        ],
        "RUNNER_MISMATCH" => [
            "App file missing · installer does not match",
            "실행 파일 누락 · 설치 원본 불일치",
            "実行ファイルなし・インストーラー不一致",
            "程序文件缺失，安装文件不匹配",
            "程式檔案遺失，安裝檔案不符",
        ],
        "RUNNER_MISMATCH.next" => [
            "Run the exact official file used for the previous install.",
            "이전에 설치할 때 사용한 것과 동일한 공식 파일을 실행하세요.",
            "前回と同じ公式ファイルを実行してください。",
            "请运行与上次安装时完全相同的官方文件。",
            "請執行與上次安裝時完全相同的官方檔案。",
        ],
        "repairMissing" => [
            "Update to restore the missing sync task.",
            "업데이트하면 누락된 동기화 작업을 복구합니다.",
            "更新時に失われた同期タスクを復元します。",
            "更新将恢复缺失的同步任务。",
            "更新將還原遺失的同步工作。",
        ],
        "repairDisabled" => [
            "Update to re-enable the sync task.",
            "업데이트하면 꺼진 동기화 작업을 다시 켭니다.",
            "更新時に同期タスクを再び有効にします。",
            "更新将重新启用同步任务。",
            "更新將重新啟用同步工作。",
        ],
        "PAUSE_FIRST" => [
            "This reservation cannot be moved",
            "현재 예약을 옮길 수 없습니다",
            "現在の予約を移行できません",
            "无法迁移当前预约",
            "無法移轉目前的預約",
        ],
        "PAUSE_FIRST.next" => [
            "Pause automatic use in the installed app, then retry.",
            "설치된 앱에서 자동 사용을 일시정지한 뒤 다시 시도하세요.",
            "インストール済みのアプリで自動使用を一時停止して再試行。",
            "请在已安装的应用中暂停自动使用，然后重试。",
            "請在已安裝的應用程式中暫停自動使用，然後重試。",
        ],
        "MISSING_TASK" | "NOT_INSTALLED" => [
            "Scheduled task missing",
            "예약 작업 누락",
            "タスクが見つかりません",
            "计划任务缺失",
            "找不到排程工作",
        ],
        "checkTaskFolder" => [
            "Check the folder and tasks in Task Scheduler.",
            "작업 스케줄러에서 폴더와 작업을 확인하세요.",
            "タスク スケジューラでフォルダーとタスクを確認。",
            "请在任务计划程序中检查文件夹和任务。",
            "請在工作排程器中檢查資料夾和工作。",
        ],
        "TASK_COMMAND" => [
            "Task command changed",
            "예약 작업의 실행 파일이 변경됨",
            "タスクの実行ファイルが変更されました",
            "任务的执行文件已更改",
            "工作的執行檔已變更",
        ],
        "TASK_COMMAND.next" => [
            "Check the task in Task Scheduler before retrying.",
            "작업 스케줄러에서 실행 경로를 확인하세요.",
            "タスク スケジューラで実行パスを確認。",
            "请在任务计划程序中检查执行路径。",
            "請在工作排程器中檢查執行路徑。",
        ],
        "TASK_ACTION" => [
            "Task disabled or changed",
            "작업이 꺼졌거나 변경됨",
            "タスクが無効または変更済み",
            "任务已禁用或更改",
            "工作已停用或變更",
        ],
        "checkSetup" => [
            "Run the downloaded app to check tasks.",
            "다운로드한 앱을 열어 작업을 점검하세요.",
            "ダウンロードしたアプリでタスクを確認。",
            "请打开下载的应用检查任务。",
            "請開啟下載的應用程式檢查工作。",
        ],
        "NOT_MIGRATABLE" => [
            "Wait for this reservation to finish",
            "현재 예약 완료 후 다시 시도하세요",
            "予約完了後に再試行",
            "请等待当前预约完成",
            "請等待目前預約完成",
        ],
        "MIGRATION" => [
            "Setup was interrupted",
            "설치가 중단되었습니다",
            "セットアップが中断されました",
            "安装已中断",
            "安裝已中斷",
        ],
        "migrationHint" => [
            "Check the backup before restoring.",
            "복구 전에 백업과 예약 상태를 확인하세요.",
            "復元前にバックアップと予約を確認します。",
            "恢复前请检查备份和预约。",
            "復原前請檢查備份與預約。",
        ],
        "checkRecovery" => [
            "Check recovery",
            "복구 점검",
            "復元の確認",
            "检查恢复条件",
            "檢查復原條件",
        ],
        "recoverReady" => [
            "Ready to restore",
            "복구할 수 있습니다",
            "復元できます",
            "可以恢复",
            "可以復原",
        ],
        "recover" => ["Restore", "복구", "復元", "恢复", "復原"],
        "recoverPaused" => [
            "Restore settings only",
            "설정만 복구",
            "設定のみ復元",
            "仅恢复设置",
            "僅復原設定",
        ],
        "recoverExpiredHint" => [
            "Reservation expired. Automatic use will be paused.",
            "예약이 만료되어 자동 사용을 일시정지합니다.",
            "予約期限切れのため自動使用を一時停止します。",
            "预约已过期，将暂停自动使用。",
            "預約已過期，將暫停自動使用。",
        ],
        "confirmPaused" => [
            "Restore settings only? The expired reservation will be cleared and automatic use will stay paused until you start it again.",
            "만료된 예약을 해제하고 설정만 복구할까요? 다시 시작할 때까지 자동 사용은 일시정지됩니다.",
            "期限切れの予約を解除し、設定のみ復元しますか？ 再開するまで自動使用は一時停止します。",
            "要取消过期的预约并仅恢复设置吗？自动使用将暂停，直到您重新启动。",
            "要取消過期的預約並僅復原設定嗎？自動使用將暫停，直到您重新啟動。",
        ],
        "restoredPaused" => [
            "Settings restored · automatic use paused",
            "설정 복구 완료 · 자동 사용 일시정지",
            "設定を復元しました・自動使用は一時停止中",
            "设置已恢复 · 自动使用已暂停",
            "設定已復原 · 自動使用已暫停",
        ],
        "recoverJob" => [
            "Restore previous settings and the scheduled time.",
            "기존 설정과 예약 시각을 복원합니다.",
            "以前の設定と予約時刻を復元します。",
            "恢复原来的设置和预约时间。",
            "復原原有設定與預約時間。",
        ],
        "recoverSettings" => [
            "Restore the state before setup.",
            "설치 전 상태로 되돌립니다.",
            "セットアップ前の状態に戻します。",
            "恢复安装前的状态。",
            "復原安裝前的狀態。",
        ],
        "confirmRecovery" => [
            "Restore the state before setup?",
            "설치 전 상태로 복구하시겠습니까?",
            "セットアップ前の状態に戻しますか？",
            "要恢复安装前的状态吗？",
            "要復原安裝前的狀態嗎？",
        ],
        "recovered" => ["Restored", "복구 완료", "復元しました", "已恢复", "已復原"],
        "recoveredHint" => [
            "Close this window or check again to continue setup.",
            "창을 닫거나 다시 확인을 눌러 설치를 계속하세요.",
            "閉じるか再確認してセットアップを続けます。",
            "关闭窗口或重新检查以继续安装。",
            "關閉視窗或重新檢查以繼續安裝。",
        ],
        "NO_MIGRATION" => [
            "No interrupted setup found",
            "복구할 설치 기록이 없습니다",
            "復元対象はありません",
            "没有需要恢复的安装",
            "沒有需要復原的安裝",
        ],
        "RECOVERY_CHANGED" => [
            "Reservation changed. Restore stopped.",
            "예약 상태가 달라 복구를 중단했습니다",
            "予約状態が変わったため復元を中止しました",
            "预约状态已改变，恢复已停止",
            "預約狀態已變更，已停止復原",
        ],
        "RECOVERY_TIME" => [
            "Check again after expiry",
            "만료 후 다시 점검하세요",
            "期限が過ぎたら再確認してください",
            "请在过期后重新检查",
            "請在過期後重新檢查",
        ],
        "RECOVERY_TIME.next" => [
            "You can then check whether settings can be restored.",
            "설정만 복구할 수 있는지 확인할 수 있습니다.",
            "設定のみ復元できるか確認できます。",
            "届时可检查能否仅恢复设置。",
            "屆時可檢查能否僅復原設定。",
        ],
        "BACKUP" => [
            "Backup could not be verified",
            "백업을 확인할 수 없습니다",
            "バックアップを確認できません",
            "无法验证备份",
            "無法驗證備份",
        ],
        "CLI_PATH" => [
            "Check the Codex CLI location",
            "Codex CLI 실행 경로 확인 필요",
            "Codex CLI の場所を確認",
            "请检查 Codex CLI 路径",
            "請檢查 Codex CLI 路徑",
        ],
        "CLI_PATH.next" => [
            "Check for missing or duplicate files in npm root -g.",
            "npm root -g에서 실행 파일 누락이나 중복을 확인하세요.",
            "npm root -g で実行ファイルの不足や重複を確認",
            "用 npm root -g 检查缺失或重复的程序文件。",
            "用 npm root -g 檢查遺失或重複的程式檔案。",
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
/// A concrete next step for errors the user can fix locally. Other codes keep
/// the generic "open Details" hint.
pub fn next_step(l: usize, code: &str) -> Option<&'static str> {
    match code {
        "MIGRATION" => Some(tr(l, "migrationHint")),
        "PAUSE_FIRST" => Some(tr(l, "PAUSE_FIRST.next")),
        "MISSING_TASK" | "NOT_INSTALLED" | "TASK_ACTION" => Some(tr(l, "checkSetup")),
        "RUNNER_MISMATCH" => Some(tr(l, "RUNNER_MISMATCH.next")),
        "TASK_COMMAND" => Some(tr(l, "TASK_COMMAND.next")),
        "RECOVERY_TIME" => Some(tr(l, "RECOVERY_TIME.next")),
        "NO_CLI" => Some(tr(l, "NO_CLI.next")),
        "CLI_VERSION" => Some(tr(l, "CLI_VERSION.next")),
        "CLI_PATH" => Some(tr(l, "CLI_PATH.next")),
        _ => None,
    }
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
#[test]
fn cli_errors_are_distinct() {
    for l in 0..5 {
        let codes = ["NO_CLI", "CLI_VERSION", "CLI_PATH"];
        let titles = codes.map(|c| tr(l, c));
        let steps = codes.map(|c| next_step(l, c).unwrap());
        for i in 0..3 {
            assert_ne!(titles[i], tr(l, "unmapped"), "{l} {}", codes[i]);
            assert!(steps[i].contains("npm "), "{l} {}", codes[i]);
            for j in i + 1..3 {
                assert_ne!(titles[i], titles[j], "{l}");
                assert_ne!(steps[i], steps[j], "{l}");
            }
        }
        assert!(steps[1].contains("@latest") && steps[2].contains("npm root -g"));
        for k in ["TIME_KEPT", "never", "unknown", "last"] {
            assert_ne!(tr(l, k), tr(l, "unmapped"), "{l} {k}");
        }
    }
    assert!(next_step(0, "TIME").is_none() && next_step(0, "ACCOUNT").is_none());
}
