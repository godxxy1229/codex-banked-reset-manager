//! A user-opened, read-only native guide. No scheduler, profile or network
//! access. The existing CLI documentation opens only on an explicit click.
use super::*;
use windows_sys::Win32::UI::Controls::CheckRadioButton;

pub(super) const RESOURCE: *const u16 = 201 as *const u16;
const FIRST: i32 = 101;
const LAST: i32 = 104;
const BODY: i32 = 110;
const CLI_HELP: i32 = 111;

struct Pages {
    tabs: [&'static str; 4],
    text: [&'static str; 4],
    close: &'static str,
}

const GUIDES: [Pages; 5] = [
    Pages {
        tabs: ["First steps", "Scheduled", "Too late", "Unconfirmed"],
        text: [
            "Automatic use starts paused. Choose Start automatic use on just one PC per account.\r\n\r\nThe manager tries the earliest reset about 5 minutes before expiry. Future resets are included. It never buys resets.",
            "The planned time is on the left (09:55), expiry on the right (10:00). Keep the PC on, signed in and online.\r\n\r\nClosing the window keeps the schedule. Pause automatic use to stop new requests. Refresh schedule does not redeem a reset.",
            "A new Windows reservation needs at least 18 minutes 45 seconds before expiry.\r\n\r\nCheck Usage limit resets in Codex for manual use. If a previous result is uncertain, check your reset history first.",
            "A request may have succeeded even if no reply arrived. Check your reset history in Codex first.\r\n\r\nDetails shows the last result and any error code. Restarting the manager will not resend an uncertain request.",
        ],
        close: "Close",
    },
    Pages {
        tabs: ["처음 시작", "예약됨", "시간 부족", "결과 불명"],
        text: [
            "처음 설치하면 자동 사용은 꺼져 있습니다. 계정당 한 대의 PC에서만 ‘자동 사용 시작’을 누르세요.\r\n\r\n가장 먼저 만료되는 항목을 골라 만료 약 5분 전에 사용을 시도합니다. 이후 생긴 항목도 예약하며 새로 구매하지 않습니다.",
            "왼쪽은 사용 예정 시각(09:55), 오른쪽은 만료 시각(10:00)입니다. PC를 켜고 로그인과 인터넷 연결을 유지하세요.\r\n\r\n창을 닫아도 예약은 유지됩니다. 새 요청을 막으려면 일시정지하세요. ‘예약 새로고침’만으로는 사용되지 않습니다.",
            "Windows에서 새로 예약하려면 만료까지 최소 18분 45초가 남아 있어야 합니다.\r\n\r\nCodex의 Usage limit resets에서 직접 사용할 수 있는지 확인하세요. 결과가 불명인 경우에는 사용 내역을 먼저 확인하세요.",
            "응답을 받지 못해도 이미 사용됐을 수 있습니다. 먼저 Codex에서 초기화 내역을 확인하세요.\r\n\r\n‘상세 정보’에서 최근 결과와 오류 코드를 볼 수 있습니다. 앱을 다시 열어도 결과가 불분명한 요청을 다시 보내지 않습니다.",
        ],
        close: "닫기",
    },
    Pages {
        tabs: ["はじめに", "予約済み", "時間不足", "結果不明"],
        text: [
            "初期状態は一時停止中です。アカウントごとに 1 台の PC でのみ自動使用を開始してください。\r\n\r\n期限が最も近いものを約 5 分前に使用します。今後の付与分も予約します。購入は行いません。",
            "左は使用予定時刻（09:55）、右は期限（10:00）です。PC を起動し、ログインと接続を維持してください。\r\n\r\nウィンドウを閉じても予約は有効です。新しい要求は一時停止で止まります。予約の更新だけでは使用しません。",
            "Windows で新たに予約するには期限まで 18 分 45 秒以上必要です。\r\n\r\nCodex の Usage limit resets で手動使用の可否を確認します。結果が不明な場合は先に履歴を確認してください。",
            "応答がなくても使用済みの可能性があります。まず Codex のリセット履歴を確認してください。\r\n\r\n詳細で直近の結果とエラーコードを確認できます。再起動しても結果不明の要求は再送しません。",
        ],
        close: "閉じる",
    },
    Pages {
        tabs: ["入门", "已预约", "时间不足", "结果未知"],
        text: [
            "安装后默认为暂停。每个账户只在一台电脑上启用自动使用。\r\n\r\n程序会在最早到期的重置次数到期前约 5 分钟尝试使用。之后新增的次数也会预约，不会购买新的次数。",
            "左侧是预计使用时间（09:55），右侧是到期时间（10:00）。请保持电脑开机、登录并联网。\r\n\r\n关闭窗口不会取消预约。暂停自动使用可停止新请求。刷新预约不会使用重置次数。",
            "Windows 上创建预约时，距离到期至少要有 18 分 45 秒。\r\n\r\n请在 Codex 的 Usage limit resets 中确认能否手动使用。如上次结果未知，请先查看历史记录。",
            "即使没有收到回复，也可能已经使用。请先查看 Codex 的重置记录。\r\n\r\n可在详情中查看上次结果和错误代码。重启不会重发结果未知的请求。",
        ],
        close: "关闭",
    },
    Pages {
        tabs: ["入門", "已預約", "時間不足", "結果未知"],
        text: [
            "安裝後預設為暫停。每個帳戶只在一台電腦上啟用自動使用。\r\n\r\n程式會在最早到期的重設次數到期前約 5 分鐘嘗試使用。之後新增的次數也會預約，不會購買新的次數。",
            "左側是預計使用時間（09:55），右側是到期時間（10:00）。請保持電腦開機、登入並連網。\r\n\r\n關閉視窗不會取消預約。暫停自動使用可停止新要求。重新整理預約不會使用重設次數。",
            "Windows 上建立預約時，距離到期至少要有 18 分 45 秒。\r\n\r\n請在 Codex 的 Usage limit resets 中確認能否手動使用。若上次結果未知，請先查看歷史記錄。",
            "即使沒有收到回覆，也可能已經使用。請先查看 Codex 的重設記錄。\r\n\r\n可在詳細資料中查看上次結果和錯誤碼。重新啟動不會重送結果未知的要求。",
        ],
        close: "關閉",
    },
];

pub(super) struct Guide {
    pub(super) initial: usize,
    pub(super) tabs: [&'static str; 4],
    pub(super) text: [String; 4],
}

// Keep the four examples, replacing only the relevant one with the user's
// current next step. All content comes from the same snapshot as the window.
pub(super) fn pages(s: &View) -> Guide {
    let base = &GUIDES[s.l];
    let mut guide = Guide {
        initial: 0,
        tabs: base.tabs,
        text: base.text.map(String::from),
    };
    let key = s.effective();
    let runner_note = s.runner_note();
    if runner_note.is_some()
        || s.provisional()
        || s.elapsed()
        || s.held()
        || s.warning()
        || s.cleanup_pending()
        || matches!(key, "MISSED" | "delayed")
        || s.data["lastResult"] == "INDETERMINATE" && !s.late()
    {
        // Even switching tabs must not suggest redeeming an uncertain reset.
        guide.text[2] = base.text[2].lines().next().unwrap_or_default().into();
        if !s.setup {
            // Omit the first-use invitation while a check or recovery is needed.
            guide.text[0] = base.text[0].lines().last().unwrap_or_default().into();
        }
    }
    if let Some(note) = runner_note {
        guide.tabs[0] = s.t("recover");
        guide.text[0] = format!("{}\r\n\r\n{note}", s.setup_hint());
        return guide;
    }
    let (index, tab, body) = match key {
        "ACCOUNT" | "LOGIN" | "accountReady" => {
            let (title, hint) = if s.setup {
                (s.t(key), s.setup_hint().to_owned())
            } else {
                s.message()
            };
            let tab = if s.held() {
                s.t("onHold")
            } else {
                s.t("accountTab")
            };
            (usize::from(s.on()), tab, format!("{title}\r\n\r\n{hint}"))
        }
        "syncMissing" | "syncDisabled" | "syncUnknown" | "delayed" => {
            let hint = next_step(s.l, key).unwrap_or_else(|| s.t("syncRetry"));
            let mut body = format!("{}\r\n\r\n{hint}", s.t(key));
            if s.previous_problem() && s.data["lastResult"] == "INDETERMINATE" {
                body.push_str(&format!("\r\n\r\n{}", s.t("historyFirst")));
            }
            (1, s.t("checksTab"), body)
        }
        "SIGNATURE" | "LONG_PATH" | "SCHEMA" | "CLI_PATH" | "NO_CLI" | "CLI_VERSION" => {
            let (title, hint) = s.message();
            (
                usize::from(s.on()),
                "Codex CLI",
                format!("{title}\r\n\r\n{hint}"),
            )
        }
        _ if s.setup => return guide,
        "pauseFailed" => {
            let mut body = format!("{}\r\n\r\n{}", s.t("pauseFailedNotice"), s.t("pauseRetry"));
            if s.terminal_problem() == Some("INDETERMINATE") {
                body.push_str(&format!("\r\n{}", s.t("historyFirst")));
            }
            (1, s.t("attention"), body)
        }
        "pending" => (
            3,
            s.t("pendingTab"),
            format!("{}\r\n\r\n{}", s.t("pending"), s.t("pendingHint")),
        ),
        "QUARANTINE" | "EARLIER_TOO_LATE" if s.on() && !s.elapsed() && !s.provisional() => {
            let reason = if key == "EARLIER_TOO_LATE" {
                format!("{}\r\n{}", s.t(key), s.t(controller::TOO_LATE))
            } else if s.removed() {
                s.t("heldHistory").into()
            } else {
                s.t("historyFirst").into()
            };
            (
                1,
                s.t("onHold"),
                format!("{reason}\r\n\r\n{}", s.t("guideRefresh")),
            )
        }
        controller::WAITING_FOR_PREVIOUS => (
            2,
            s.t("waitTab"),
            format!("{}\r\n\r\n{}", s.late_hint(), s.t("previousHelp")),
        ),
        controller::TOO_LATE => {
            guide.initial = 2;
            return guide;
        }
        _ if s.provisional()
            || s.elapsed()
            || key == "MISSED"
            || !s.scheduled() && s.data["lastResult"] == "INDETERMINATE" =>
        {
            guide.initial = 3;
            return guide;
        }
        _ if (s.warning() && (!s.scheduled() || key == "BUSY")) || s.cleanup_pending() => {
            let (title, hint) = s.message();
            (1, s.t("attention"), format!("{title}\r\n\r\n{hint}"))
        }
        _ if s.scheduled() => {
            guide.initial = 1;
            return guide;
        }
        _ if s.on() => (1, s.t("checksTab"), s.t("emptyHelp").into()),
        _ => return guide,
    };
    guide.initial = index;
    guide.tabs[index] = tab;
    guide.text[index] = body;
    guide
}

unsafe fn select(h: HWND, requested: Option<i32>) -> i32 {
    let guide = pages(&view());
    let page = requested.unwrap_or(FIRST + guide.initial as i32);
    for (i, text) in guide.tabs.iter().enumerate() {
        SetDlgItemTextW(h, FIRST + i as i32, wide(text).as_ptr());
    }
    CheckRadioButton(h, FIRST, LAST, page);
    SetDlgItemTextW(h, BODY, wide(&guide.text[(page - FIRST) as usize]).as_ptr());
    page
}

pub(super) unsafe extern "system" fn dialog(h: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
    match msg {
        WM_INITDIALOG => {
            let l = view().l;
            SetWindowTextW(h, wide(&format!("Codex · {}", tr(l, "guide"))).as_ptr());
            SetDlgItemTextW(h, CLI_HELP, wide(tr(l, "help")).as_ptr());
            SetDlgItemTextW(h, IDOK, wide(GUIDES[l].close).as_ptr());
            let page = select(h, None);
            SetFocus(GetDlgItem(h, page));
            return 0;
        }
        WM_COMMAND if w >> 16 == 0 => match w as i32 {
            FIRST..=LAST => {
                select(h, Some(w as i32));
            }
            CLI_HELP => link(h, "https://developers.openai.com/codex/cli/"),
            IDOK | IDCANCEL => {
                EndDialog(h, 0);
            }
            _ => return 0,
        },
        WM_CLOSE => {
            EndDialog(h, 0);
        }
        _ => return 0,
    }
    1
}

pub(super) unsafe fn open(h: HWND) {
    DialogBoxParamW(GetModuleHandleW(null()), RESOURCE, h, Some(dialog), 0);
}
