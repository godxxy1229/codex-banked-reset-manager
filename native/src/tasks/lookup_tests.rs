//! COM tests use only a fresh scheduler folder and triggerless dummy actions.
use super::*;
use crate::model::{Job, check_active, inventory_of};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    E_ACCESSDENIED, SCHED_E_INVALID_TASK, SCHED_E_SERVICE_NOT_RUNNING,
};

const CURRENT: &str = "Consume-Current";
const OLD: &str = "Consume-Old";

#[test]
fn only_confirmed_absence_allows_recovery_or_creation() {
    let folder = |code, create| {
        resolve_folder(
            Err(windows::core::Error::from_hresult(code)),
            create,
            || Err("CREATE_ATTEMPTED"),
        )
        .err()
    };
    let task =
        |code, check| resolve_task(Err(windows::core::Error::from_hresult(code)), || check).err();
    assert_eq!(task(FILE_NOT_FOUND, Ok(())), Some("MISSING_TASK"));
    assert_eq!(task(FILE_NOT_FOUND, Err("SCHEDULER")), Some("SCHEDULER"));
    assert_eq!(task(PATH_NOT_FOUND, Ok(())), Some("TASK"));
    for code in [FILE_NOT_FOUND, PATH_NOT_FOUND] {
        assert_eq!(folder(code, false), Some("NOT_INSTALLED"));
        assert_eq!(folder(code, true), Some("CREATE_ATTEMPTED"));
    }
    for code in [
        E_ACCESSDENIED,
        SCHED_E_SERVICE_NOT_RUNNING,
        SCHED_E_INVALID_TASK,
        HRESULT::from_win32(1722),      // RPC server unavailable
        HRESULT(0x8004_0002u32 as i32), // same low word, different facility
    ] {
        assert_eq!(task(code, Ok(())), Some("TASK"));
        for create in [false, true] {
            assert_eq!(folder(code, create), Some("SCHEDULER"));
        }
    }
    // A property can fail after lookup. This is never proof of absence.
    assert_eq!(com::<()>(Err(FILE_NOT_FOUND.into())), Err("SCHEDULER"));
}

#[test]
fn only_inactive_history_can_skip_xml() {
    let list = Listing::Inventory(Some(CURRENT));
    assert!(!list.needs_xml(OLD, TASK_STATE_DISABLED, false));
    assert!(Listing::Full.needs_xml(OLD, TASK_STATE_DISABLED, false));
    for name in [SYNC, CURRENT] {
        assert!(list.needs_xml(name, TASK_STATE_DISABLED, false));
    }
    assert!(list.needs_xml(OLD, TASK_STATE_DISABLED, true));
    for state in [TASK_STATE_RUNNING, TASK_STATE_QUEUED] {
        assert!(list.needs_xml(OLD, state, false));
        let task = Task {
            name: OLD.into(),
            xml: String::new(),
            enabled: false,
            running: running(state),
        };
        assert!(task.running);
        assert_eq!(check_active(&[task], None), Err("EXTRA_TASK"));
    }
    for state in [TASK_STATE_UNKNOWN, TASK_STATE_READY] {
        assert!(list.needs_xml(OLD, state, false));
        assert!(!running(state));
    }
}

// No trigger, no on-demand start, no real executable, no manager arguments.
fn dummy(enabled: bool) -> String {
    format!(
        r#"<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<Settings><AllowStartOnDemand>false</AllowStartOnDemand><Hidden>true</Hidden><Enabled>{enabled}</Enabled></Settings>
<Actions><Exec><Command>C:\Nonexistent\inventory-test.exe</Command></Exec></Actions></Task>"#
    )
}

#[test]
#[ignore = "Creates and removes isolated Windows scheduler folders"]
fn missing_folder_and_missing_task_are_distinct() {
    Tasks::isolated(|parent| {
        let name = unsafe { parent.0.Name().unwrap() }.to_string();
        let child = format!(r"{name}\Child");
        assert_eq!(
            Tasks::open_folder(&child, false).err(),
            Some("NOT_INSTALLED")
        );
        let folder = Tasks::open_folder(&child, true).unwrap();
        let reopened = Tasks::open_folder(&child, true);
        let missing = folder.get(CURRENT).err();
        unsafe { parent.0.DeleteFolder(&BSTR::from("Child"), 0).unwrap() };
        assert!(reopened.is_ok());
        assert_eq!(missing, Some("MISSING_TASK"));
        assert_eq!(folder.get(CURRENT).err(), Some("NOT_INSTALLED"));
        assert_eq!(
            Tasks::open_folder(&child, false).err(),
            Some("NOT_INSTALLED")
        );
    });
}

#[test]
#[ignore = "Creates and removes isolated, triggerless Windows tasks"]
fn inventory_reads_hidden_tasks_and_refreshes_definitions() {
    let temp = tempfile::tempdir().unwrap();
    TEST_ROOT.with_borrow_mut(|path| *path = Some(temp.path().into()));
    Tasks::isolated(|tasks| {
        for name in [SYNC, CURRENT, OLD] {
            tasks.register(name, &dummy(false)).unwrap();
        }
        let full = tasks.list().unwrap();
        assert_eq!(full.len(), 3);
        assert!(
            full.iter()
                .all(|t| !t.enabled && !t.running && !t.xml.is_empty())
        );
        for current in [None, Some(CURRENT)] {
            let items = tasks.inventory_list(current).unwrap();
            assert_eq!(items.len(), full.len());
            for t in &items {
                let original = full.iter().find(|v| v.name == t.name).unwrap();
                assert_eq!((t.enabled, t.running), (original.enabled, original.running));
                if t.name == SYNC || Some(t.name.as_str()) == current {
                    assert!(t.xml == original.xml);
                } else {
                    assert!(t.xml.is_empty());
                }
            }
            assert_eq!(inventory_of(&items, None), Ok(()));
        }
        // A second pass must see both an altered definition and an unexpected task.
        tasks
            .register(
                CURRENT,
                &dummy(false).replace("inventory-test.exe", "changed.exe"),
            )
            .unwrap();
        tasks.register("Unexpected", &dummy(true)).unwrap();
        let items = tasks.inventory_list(Some(CURRENT)).unwrap();
        assert_eq!(items.len(), 4);
        assert!(
            items
                .iter()
                .any(|t| t.name == CURRENT && t.xml.contains("changed.exe"))
        );
        assert!(
            items
                .iter()
                .any(|t| t.name == "Unexpected" && t.enabled && !t.xml.is_empty())
        );
        assert_eq!(inventory_of(&items, None), Err("EXTRA_TASK"));
        tasks.disable("Unexpected").unwrap();
        assert!(tasks.list().unwrap().iter().all(|t| !t.xml.is_empty()));
        assert!(!tasks.get(OLD).unwrap().xml.is_empty());

        let history = temp.path().join("manifests");
        std::fs::create_dir(&history).unwrap();
        std::fs::write(history.join("old.json"), b"{").unwrap();
        let items = tasks.inventory_list(None).unwrap();
        assert_eq!(inventory_of(&items, None), Err("JSON"));
        assert_eq!(crate::model::inventory(tasks, None), Err("JSON"));
        std::fs::write(
            history.join("old.json"),
            br#"{"armed":false,"state":"DISARMED"}"#,
        )
        .unwrap();
        // Exercise the long-history path, including changes between checks.
        for i in 0..64 {
            tasks.register(&format!("Old-{i}"), &dummy(false)).unwrap();
        }
        crate::model::inventory(tasks, None).unwrap();
        std::fs::write(
            history.join("old.json"),
            br#"{"armed":true,"state":"ARMED"}"#,
        )
        .unwrap();
        assert_eq!(crate::model::inventory(tasks, None), Err("EXTRA_JOB"));
        std::fs::write(history.join("old.json"), b"{").unwrap();
        assert_eq!(crate::model::inventory(tasks, None), Err("JSON"));
        tasks.register("Unexpected", &dummy(true)).unwrap();
        assert_eq!(crate::model::inventory(tasks, None), Err("EXTRA_TASK"));
    });
    TEST_ROOT.with_borrow_mut(|path| *path = None);
}

// Report COM alone and the part under both locks that scans tasks and history.
// With a current job this includes the second scan. No CLI or live sync runs.
fn measure(tasks: &Tasks, dir: &Path, current: Option<&Job>, old: usize) {
    let scan = |full| {
        if full {
            tasks.list().unwrap()
        } else {
            tasks
                .inventory_list(current.map(|j| j.name.as_str()))
                .unwrap()
        }
    };
    let mut com_times = [Vec::new(), Vec::new()];
    let mut locked_times = [Vec::new(), Vec::new(), Vec::new()];
    for round in 0..23 {
        for mode in [round % 3, (round + 1) % 3, (round + 2) % 3] {
            let _controller = lock(&dir.join("controller.lock")).unwrap();
            let _dispatch = lock(&dir.join("dispatch.lock")).unwrap();
            let start = Instant::now();
            if mode == 2 {
                crate::model::inventory(tasks, current).unwrap();
                if current.is_some() {
                    check_active(&scan(false), current).unwrap();
                }
                if round >= 2 {
                    locked_times[mode].push(start.elapsed());
                }
                continue;
            }
            let first = scan(mode == 0);
            let elapsed = start.elapsed();
            inventory_of(&first, current).unwrap();
            if current.is_some() {
                check_active(&scan(mode == 0), current).unwrap();
            }
            let locked = start.elapsed();
            let active = if current.is_some() { 2 } else { 0 };
            assert_eq!(first.len(), old + active);
            assert_eq!(
                first.iter().filter(|t| !t.xml.is_empty()).count(),
                if mode == 0 { old + active } else { active }
            );
            if round >= 2 {
                com_times[mode].push(elapsed);
                locked_times[mode].push(locked);
            }
        }
    }
    fn stats(mut samples: Vec<Duration>) -> String {
        samples.sort_unstable();
        let ms = |index: usize| samples[index].as_secs_f64() * 1000.;
        format!("{:.3}/{:.3}", ms(10), ms(19)) // median and nearest-rank p95 of 21
    }
    let [full, inventory] = com_times.map(stats);
    let [locked_full, locked_inventory, checked] = locked_times.map(stats);
    println!(
        "disabled={old} mixed={} ms p50/p95: COM {full} -> {inventory}, locked scans {locked_full} -> {locked_inventory} -> {checked}",
        current.is_some()
    );
}

// cargo test --offline --locked --release tasks::lookup_tests::benchmark_inventory -- --ignored --nocapture
#[test]
#[ignore = "Measures full and selective COM reads in a temporary scheduler folder"]
fn benchmark_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let history = dir.join("manifests");
    std::fs::create_dir(&history).unwrap();
    let mut record = br#"{"armed":false,"state":"DISARMED"}"#.to_vec();
    record.resize(2003, b' ');
    let job = Job {
        name: CURRENT.into(),
        path: history.join("current.json"),
        data: serde_json::Value::Null,
        t: 0,
    };
    TEST_ROOT.with_borrow_mut(|path| *path = Some(dir.into()));
    Tasks::isolated(|tasks| {
        let mut previous = 0;
        for old in [0, 26, 100, 500, 1000] {
            for i in previous..old {
                tasks
                    .register(&format!("Consume-Old-{i}"), &dummy(false))
                    .unwrap();
                std::fs::write(history.join(format!("old-{i}.json")), &record).unwrap();
            }
            previous = old;
            measure(tasks, dir, None, old);
            tasks.register(SYNC, &dummy(true)).unwrap();
            tasks.register(CURRENT, &dummy(true)).unwrap();
            measure(tasks, dir, Some(&job), old);
            tasks.delete(CURRENT).unwrap();
            tasks.delete(SYNC).unwrap();
        }
    });
    TEST_ROOT.with_borrow_mut(|path| *path = None);
}
