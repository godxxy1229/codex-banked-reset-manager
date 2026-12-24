//! The repeating reservation and the single start of beta.7. The COM test only
//! registers tasks that are days away, so nothing here ever starts a program.
use super::*;
use windows::Win32::Foundation::SYSTEMTIME;

const T: i64 = 2_000_000_000;
const BIN: &str = r"C:\test & dir\app.exe";
const FILE: &str = r"C:\test & dir\a.json";
const REPETITION: &str = "<Repetition><Interval>PT1M</Interval><Duration>PT8M30S</Duration><StopAtDurationEnd>false</StopAtDurationEnd></Repetition>";

fn job() -> (&'static Path, i64) {
    (Path::new(FILE), T)
}
fn task(xml: String) -> Task {
    Task {
        name: "sample".into(),
        enabled: true,
        running: false,
        xml,
    }
}
fn current() -> String {
    xml(Path::new(BIN), Some(job())).unwrap()
}
fn beta7() -> String {
    beta7_xml(Path::new(BIN), job()).unwrap()
}
/// The results of verify, verify_beta7 and verify_installed.
fn results(xml: String) -> [bool; 3] {
    let (task, bin) = (task(xml), Path::new(BIN));
    [
        task.verify(bin, Some(job()), None).is_ok(),
        task.verify_beta7(bin, job()).is_ok(),
        task.verify_installed(bin, job()).is_ok(),
    ]
}
fn altered(xml: &str, from: &str, to: &str) -> String {
    let changed = xml.replacen(from, to, 1);
    assert_ne!(changed, xml, "{from}");
    changed
}

#[test]
fn each_version_accepts_only_its_own_reservation() {
    assert!(current().contains(REPETITION));
    assert_eq!(results(current()), [true, false, true]);
    let single = format!(
        "<Triggers><TimeTrigger><StartBoundary>{}</StartBoundary><EndBoundary>{}</EndBoundary></TimeTrigger></Triggers>",
        utc(T - 525),
        utc(T - 15)
    );
    assert!(beta7().contains(&single));
    assert_eq!(results(beta7()), [false, true, true]);
    // Neither form is accepted for another time, manifest or program.
    for xml in [current(), beta7()] {
        let task = task(xml);
        let bin = Path::new(BIN);
        for other in [(job().0, T + 60), (Path::new(r"C:\other.json"), T)] {
            assert!(task.verify_installed(bin, other).is_err());
        }
        let other = Path::new(r"C:\other.exe");
        assert_eq!(task.verify_installed(other, job()), Err("TASK_COMMAND"));
    }
}

#[test]
fn a_python_reservation_still_starts_once() {
    let temp = tempfile::tempdir().unwrap();
    TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
    let dir = temp.path().join("runners");
    std::fs::create_dir(&dir).unwrap();
    let bytes = b"placeholder";
    let script = dir.join(format!("codex_reset_guard-{}.py", digest(bytes)));
    std::fs::write(&script, bytes).unwrap();
    let script = string(&script).unwrap();
    let python = |xml: String| {
        let xml = altered(&xml, "app.exe", "pythonw.exe");
        let run = format!("<Arguments>\"{script}\" run ");
        task(altered(&xml, "<Arguments>run ", &run))
    };
    let verify = |t: &Task| t.verify(Path::new(BIN), Some(job()), Some(script));
    assert_eq!(verify(&python(beta7())), Ok(()));
    assert_eq!(verify(&python(current())), Err("TASK_TIME"));
    TEST_ROOT.with_borrow_mut(|r| *r = None);
}

#[test]
fn equivalent_windows_spellings_are_accepted() {
    let idle = "<RunOnlyIfIdle>false</RunOnlyIfIdle><IdleSettings><Duration>PT10M</Duration><StopOnIdleEnd>true</StopOnIdleEnd></IdleSettings></Settings>";
    let start = format!("<StartBoundary>{}</StartBoundary>", utc(T - 525));
    let moved = altered(&current(), REPETITION, "");
    for xml in [
        altered(
            &current(),
            "<StopAtDurationEnd>false</StopAtDurationEnd>",
            "",
        ),
        altered(&current(), "PT8M30S", "PT510S"),
        altered(&current(), "PT1M<", "PT60S<"),
        altered(
            &current(),
            "</TimeTrigger>",
            "<Enabled>true</Enabled></TimeTrigger>",
        ),
        altered(&current(), "</Settings>", idle),
        altered(&moved, &start, &format!("{REPETITION}{start}")),
    ] {
        assert_eq!(results(xml.clone()), [true, false, true], "{xml}");
    }
}

#[test]
fn any_other_trigger_or_limit_is_rejected() {
    let end = utc(T - 15);
    let start = utc(T - 525);
    let late = utc(T + 15);
    let early = utc(T - 585);
    let twice = format!("{REPETITION}{REPETITION}");
    for (from, to) in [
        ("PT1M<", "PT2M<"),
        ("PT1M<", "PT30S<"),
        ("<Interval>PT1M</Interval>", ""),
        ("PT8M30S", "PT8M"),
        ("PT8M30S", "PT9M"),
        ("PT8M30S", "P1D"),
        ("PT8M30S", ""),
        // Without a duration the task would repeat without an end.
        ("<Duration>PT8M30S</Duration>", ""),
        // This would stop a guard that waits for an answer.
        ("<StopAtDurationEnd>false", "<StopAtDurationEnd>true"),
        ("<StopAtDurationEnd>false", "<StopAtDurationEnd>1"),
        ("<StopAtDurationEnd>false", "<StopAtDurationEnd>"),
        (REPETITION, twice.as_str()),
        (end.as_str(), late.as_str()),
        (start.as_str(), early.as_str()),
        ("</TimeTrigger>", "<Enabled>false</Enabled></TimeTrigger>"),
        ("</TimeTrigger>", "<Enabled>0</Enabled></TimeTrigger>"),
        (
            "</TimeTrigger>",
            "<ExecutionTimeLimit>PT15M</ExecutionTimeLimit></TimeTrigger>",
        ),
        (
            "</TimeTrigger>",
            "<RandomDelay>PT1M</RandomDelay></TimeTrigger>",
        ),
        ("</TimeTrigger>", "<Other/></TimeTrigger>"),
        ("</TimeTrigger>", "</TimeTrigger><BootTrigger/>"),
        (
            "</Settings>",
            "<RunOnlyIfIdle>true</RunOnlyIfIdle></Settings>",
        ),
        (
            "</Settings>",
            "<DeleteExpiredTaskAfter>PT0S</DeleteExpiredTaskAfter></Settings>",
        ),
        (
            "</Settings>",
            "<RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure></Settings>",
        ),
        ("IgnoreNew", "Parallel"),
        ("IgnoreNew", "StopExisting"),
        ("PT15M", "PT5M"),
        ("<AllowStartOnDemand>false", "<AllowStartOnDemand>true"),
        ("<WakeToRun>true", "<WakeToRun>false"),
        ("<StartWhenAvailable>true", "<StartWhenAvailable>false"),
    ] {
        let xml = altered(&current(), from, to);
        assert_eq!(results(xml), [false; 3], "{from} -> {to}");
    }
    for (from, to) in [
        (end.as_str(), late.as_str()),
        (start.as_str(), early.as_str()),
        ("IgnoreNew", "Parallel"),
        ("PT15M", "PT5M"),
        (
            "</TimeTrigger>",
            "<Repetition><Interval>PT1M</Interval></Repetition></TimeTrigger>",
        ),
        ("<AllowStartOnDemand>false", "<AllowStartOnDemand>true"),
        ("<WakeToRun>true", "<WakeToRun>false"),
    ] {
        assert_eq!(
            results(altered(&beta7(), from, to)),
            [false; 3],
            "{from} -> {to}"
        );
    }
    let disabled = Task {
        enabled: false,
        ..task(current())
    };
    assert!(disabled.verify_installed(Path::new(BIN), job()).is_err());
}

#[test]
fn only_the_switch_of_a_disabled_task_is_dropped() {
    let bin = Path::new(BIN);
    let sync = xml(bin, None).unwrap();
    let off = "<Enabled>false</Enabled></Settings>";
    let stored = altered(&sync, "</Settings>", off);
    assert!(Task::stored(SYNC, &sync).enabled);
    let task = Task::stored(SYNC, &stored);
    assert!(!task.enabled && task.verify(bin, None, None).is_err());
    let on = task.switched_on().unwrap();
    assert!(on.enabled && on.xml == sync);
    assert_eq!(on.verify(bin, None, None), Ok(()));
    // A disabled trigger is a change of the definition.
    let trigger = altered(
        &sync,
        "</TimeTrigger>",
        "<Enabled>false</Enabled></TimeTrigger>",
    );
    assert!(Task::stored(SYNC, &trigger).enabled);
    let both = Task::stored(SYNC, &altered(&trigger, "</Settings>", off));
    let on = both.switched_on().unwrap();
    assert_eq!(on.verify(bin, None, None), Err("TASK_SETTINGS"));
    // Reported as disabled, but not by the switch.
    let unknown = Task {
        enabled: false,
        ..Task::stored(SYNC, &sync)
    };
    assert_eq!(unknown.switched_on().err(), Some("TASK_SETTINGS"));
}

#[test]
fn durations_are_read_strictly() {
    for (text, value) in [
        ("PT8M30S", 510),
        ("PT510S", 510),
        ("PT1H", 3600),
        ("PT1M", 60),
    ] {
        assert_eq!(seconds(text), Some(value));
    }
    for text in [
        "",
        "PT",
        "P1D",
        "P0DT1M",
        "PT1",
        "PTM",
        "PT+1M",
        "PT-1M",
        "PT1.5M",
        "PT30S8M",
        "PT1M1M",
        " PT1M",
        "PT99999999999S",
    ] {
        assert_eq!(seconds(text), None, "{text}");
    }
}

fn system(t: i64) -> SYSTEMTIME {
    let v = time::OffsetDateTime::from_unix_timestamp(t).unwrap();
    SYSTEMTIME {
        wYear: v.year() as _,
        wMonth: u8::from(v.month()) as _,
        wDay: v.day() as _,
        wHour: v.hour() as _,
        wMinute: v.minute() as _,
        wSecond: v.second() as _,
        ..Default::default()
    }
}
/// The starts that Windows itself plans for the reservation at t.
fn planned(task: &IRegisteredTask, t: i64) -> Vec<i64> {
    const DAY: i64 = 86_400;
    let mut count = 64;
    let mut rows = null_mut();
    let times: Vec<i64> = unsafe {
        task.GetRunTimes(&system(t - DAY), &system(t + DAY), &mut count, &mut rows)
            .unwrap();
        let times = (0..count as usize)
            .map(|i| {
                let v = *rows.add(i);
                epoch(&format!(
                    "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                    v.wYear, v.wMonth, v.wDay, v.wHour, v.wMinute, v.wSecond
                ))
                .unwrap()
            })
            .collect();
        CoTaskMemFree(Some(rows.cast()));
        times
    };
    // Windows may answer in local time. Only a whole time zone offset is removed.
    let offset = times.first().expect("no planned start") - (t - 525);
    assert!(offset % 900 == 0 && offset.abs() <= 14 * 3600, "{offset}");
    times.iter().map(|v| v - offset).collect()
}
/// Only the triggers, because the full definition names the account.
fn triggers(task: &Task) -> String {
    let doc = roxmltree::Document::parse(&task.xml).unwrap();
    let node = doc.descendants().find(|n| n.has_tag_name("Triggers"));
    task.xml[node.unwrap().range()].into()
}

#[test]
#[ignore = "Creates and removes an isolated Windows scheduler folder"]
fn windows_plans_every_start_before_the_cutoff() {
    Tasks::isolated(|tasks| {
        let bin = exe().unwrap();
        let t = now() + 3 * 86_400;
        let job = (Path::new(FILE), t);
        let name = "Consume-Test";
        let stored = |xml: &str| {
            tasks.register(name, xml).unwrap();
            let task = tasks.get(name).unwrap();
            let com = unsafe { tasks.0.GetTask(&BSTR::from(name)).unwrap() };
            (task, com)
        };
        let new = xml(&bin, Some(job)).unwrap();
        let old = beta7_xml(&bin, job).unwrap();

        let (task, com) = stored(&new);
        let shown = triggers(&task);
        assert_eq!(task.verify(&bin, Some(job), None), Ok(()), "{shown}");
        assert_eq!(task.verify_installed(&bin, job), Ok(()), "{shown}");
        assert_eq!(task.verify_beta7(&bin, job), Err("TASK_TIME"), "{shown}");
        // Nine starts from t-525 to t-45. The next one would be after the cutoff.
        let starts: Vec<_> = (0..9).map(|n| t - 525 + n * 60).collect();
        assert_eq!(planned(&com, t), starts);
        assert!(starts.iter().all(|s| (t - 525..t - 15).contains(s)));
        // Only the trigger may start it. Windows refuses a manual start.
        assert!(unsafe { com.Run(&VARIANT::default()) }.is_err());

        let (task, com) = stored(&old);
        let shown = triggers(&task);
        assert_eq!(task.verify_beta7(&bin, job), Ok(()), "{shown}");
        assert_eq!(task.verify_installed(&bin, job), Ok(()), "{shown}");
        assert_eq!(
            task.verify(&bin, Some(job), None),
            Err("TASK_TIME"),
            "{shown}"
        );
        assert_eq!(planned(&com, t), [t - 525]);

        // A definition that Windows stored and returned is judged like the original.
        let (end, late) = (utc(t - 15), utc(t + 45));
        for (from, to) in [
            ("PT1M<", "PT2M<"),
            ("PT8M30S", "PT10M"),
            ("<Duration>PT8M30S</Duration>", ""),
            ("<StopAtDurationEnd>false", "<StopAtDurationEnd>true"),
            (end.as_str(), late.as_str()),
        ] {
            let (task, _) = stored(&altered(&new, from, to));
            let shown = triggers(&task);
            assert_eq!(
                task.verify_installed(&bin, job),
                Err("TASK_TIME"),
                "{shown}"
            );
        }
    });
}
