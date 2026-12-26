//! No test here runs w32tm or contacts a time server.
use super::*;

const GOOD: R<(f64, f64)> = Ok((0.02, 0.5));

#[test]
fn corrected_readings_preserve_fractions_without_extending_sample_age() {
    let base = Duration::from_secs(1_900_000_000);
    let age = Duration::from_millis(59_999);
    for (offset, expected_ms) in [(-0.100, 59_899), (0.0, 59_999), (0.501, 60_500)] {
        let clock = Clock {
            offset,
            state: "corrected",
            tick: Instant::now(),
            base: base.as_secs_f64(),
        };
        assert_eq!(
            clock.corrected(base + age, age),
            Ok(base + Duration::from_millis(expected_ms))
        );
        let expired = Duration::from_secs(60);
        assert_eq!(clock.corrected(base + expired, expired), Err("TIME"));
    }
}

#[test]
fn chart_rows_and_their_failures() {
    let row = "Tracking example\nheader\n1, 2, 3, 0.0213, -0.5";
    assert_eq!(parse(row), Ok((0.0213, -0.5)));
    // Some locales print a decimal comma.
    assert_eq!(parse("1, 2, 3, 0,0213, -0,5"), Ok((0.0213, -0.5)));
    for silent in ["1, error: 0x800705B4", "0x800705b4\n1, 2, 3, 0.1, 0.1"] {
        assert_eq!(parse(silent), Err("NO_REPLY"));
    }
    for bad in [
        "",
        "private text",
        "1, 2, 3, 0.1",
        "1, 2, 3, 0.1, 0.1, 0.1",
        "1, x, 3, 0.1, 0.1",
        "1, 2, 3, x, 0.1",
        "1, 2, 3, 0.1, x",
        "1, 2, 3, 0.1, 0.1\nprivate text",
    ] {
        assert_eq!(parse(bad), Err("PARSE"), "{bad}");
    }
}

#[test]
fn reasons_name_each_failed_source() {
    let reason = |a, b| offset(a, b).unwrap_err();
    for code in ["TIMEOUT", "COMMAND", "NO_REPLY", "PARSE", "THREAD"] {
        assert_eq!(reason(Err(code), GOOD), format!("WINDOWS_{code}"));
        assert_eq!(reason(GOOD, Err(code)), format!("CLOUDFLARE_{code}"));
    }
    assert_eq!(reason(Ok((1.1, 0.)), GOOD), "WINDOWS_DELAY");
    assert_eq!(reason(GOOD, Ok((0., -181.))), "CLOUDFLARE_SKEW");
    assert_eq!(reason(GOOD, Ok((0.02, 1.6))), "DISAGREE");
    assert_eq!(
        reason(Err("TIMEOUT"), Ok((0., 200.))),
        "WINDOWS_TIMEOUT+CLOUDFLARE_SKEW"
    );
}

/// The rule before reasons were added, kept as the reference.
fn accepted(a: (f64, f64), b: (f64, f64)) -> bool {
    [a, b]
        .iter()
        .all(|(delay, skew)| (0.0..=1.0).contains(delay) && skew.abs() <= 180.0)
        && (a.1 - b.1).abs() <= 1.0
}

#[test]
fn acceptance_is_unchanged() {
    const NAN: f64 = f64::NAN;
    const INF: f64 = f64::INFINITY;
    let delays = [-0.1, 0., 0.5, 1., 1.01, NAN, INF];
    let skews = [
        -180.1, -180., -1., 0., 1., 1.01, 179., 180., 180.1, NAN, INF,
    ];
    let all: Vec<_> = delays.iter().flat_map(|d| skews.map(|s| (*d, s))).collect();
    for a in &all {
        for b in &all {
            let result = offset(Ok(*a), Ok(*b));
            assert_eq!(result.is_ok(), accepted(*a, *b), "{a:?} {b:?}");
            if let Ok(value) = result {
                assert_eq!(value, (a.1 + b.1) / 2.0);
            }
        }
    }
}

#[test]
fn each_reason_is_logged_once_up_to_the_limit() {
    let logged = Mutex::default();
    assert!(first(&logged, "A") && !first(&logged, "A"));
    for i in 1..REASONS {
        assert!(first(&logged, &i.to_string()));
    }
    assert!(!first(&logged, "B"));
    assert_eq!(logged.lock().unwrap().len(), REASONS);
}

#[test]
fn a_wall_clock_jump_stays_time_and_logs_one_fixed_code() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_ROOT.with_borrow_mut(|r| *r = None);
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let _reset = Reset;
    TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
    let mut clock = Clock {
        offset: 0.,
        state: "corrected",
        tick: Instant::now(),
        base: wall() - 10.,
    };
    // Nothing is created before installation.
    assert_eq!(clock.current(), Err("TIME"));
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    for name in ["logs", "state"] {
        std::fs::create_dir(temp.path().join(name)).unwrap();
    }
    for _ in 0..3 {
        assert_eq!(clock.current(), Err("TIME"));
    }
    let file = temp.path().join("logs/native.jsonl");
    let rows = std::fs::read_to_string(&file).unwrap();
    assert_eq!(rows.lines().count(), 1);
    let row: serde_json::Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(row.as_object().unwrap().len(), 3);
    assert!(row["atUtc"].is_string());
    assert_eq!(row["event"], "clock");
    assert_eq!(row["code"], "WALL_JUMP");
    // An accepted time and an old sample add nothing.
    clock.base = wall();
    clock.tick = Instant::now();
    assert!(clock.current().is_ok());
    if let Some(tick) = Instant::now().checked_sub(Duration::from_secs(61)) {
        clock.base = wall() - 61.;
        clock.tick = tick;
        assert_eq!(clock.current(), Err("TIME"));
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), rows);
}

#[test]
fn a_helper_that_cannot_start_is_a_command_failure() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("w32tm.exe");
    assert_eq!(measure(&missing, "unused.invalid"), Err("COMMAND"));
}
