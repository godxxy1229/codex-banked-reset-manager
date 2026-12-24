//! Slow, opt-in Windows integration check. Only a Rust test binary is launched,
//! with an empty test selection. No manager, CLI, credentials or live arguments.
use super::*;
use std::time::{Duration, Instant};

#[test]
#[ignore = "Waits for two real Windows triggers in a temporary scheduler folder"]
fn retry_after_exit() {
    let temp = tempfile::tempdir().unwrap();
    TEST_ROOT.with_borrow_mut(|p| *p = Some(temp.path().to_owned()));
    Tasks::isolated(|tasks| {
        let bin = exe().unwrap();
        let file = temp.path().join("unbound.json");
        let t = now() + 525 + 8;
        let spec = xml(&bin, Some((&file, t))).unwrap();
        let command = esc(&args(Some(&file)).unwrap());
        assert_eq!(spec.matches(&command).count(), 1);
        let spec = spec.replace(&command, "--exact no_such_test --list");
        assert!(!spec.contains("--live"));
        let name = "RepeatProbe";
        tasks.register(name, &spec).unwrap();
        let mut first = None;
        let start = Instant::now();
        loop {
            assert!(
                start.elapsed() < Duration::from_secs(105),
                "missing second trigger"
            );
            std::thread::sleep(Duration::from_millis(500));
            let task = unsafe { tasks.0.GetTask(&BSTR::from(name)) }.unwrap();
            let (last, code, state) = unsafe {
                (
                    task.LastRunTime().unwrap(),
                    task.LastTaskResult().unwrap(),
                    task.State().unwrap(),
                )
            };
            if state == TASK_STATE_RUNNING || state == TASK_STATE_QUEUED || code == 0x41303 {
                continue;
            }
            assert_eq!(code, 0);
            // Task Scheduler DATE uses days. Allow for sub-second timestamp precision.
            let previous = *first.get_or_insert(last);
            if last > previous {
                let seconds = (last - previous) * 86400.0;
                println!("Two completed triggers, {seconds:.1}s apart");
                assert!((45.0..=75.0).contains(&seconds));
                break;
            }
        }
    });
    TEST_ROOT.with_borrow_mut(|p| *p = None);
}
