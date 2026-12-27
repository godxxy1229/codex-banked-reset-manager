//! Synthetic status and delivery faults. No window, tray icon or scheduler.
use super::super::TrayEvent;
use super::*;
use serde_json::json;
use std::{fs, sync::mpsc, thread};
use windows_sys::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;

fn snapshot(disabled: bool) -> Value {
    json!({"enabled":true, "lastSync":"2030-01-01T00:00:00Z",
        "syncState":if disabled { "disabled" } else { "ready" },
        "lastResult":"FAILED", "lastResultJobId":"same-job", "lastFailureCode":"FAKE"})
}

fn manager() -> View {
    View {
        data: json!({"enabled":true}),
        ..View::default()
    }
}

fn start_refresh(view: &mut View, updates: &Updates) {
    let op = view.refresh_op();
    assert_eq!(op, "check");
    assert!(view.begin_command(op));
    updates.begin_command();
    assert!(!view.begin_command(op));
}

fn receive(view: &mut View, updates: &Updates) -> bool {
    let old = view.clone();
    let done = updates.take_completion().unwrap();
    view.end_command(&done.result);
    view.complete_command(done.op, done.result.err(), done.data);
    assert!(!view.busy && view.progress.is_none() && !view.starting);
    assert!(updates.take_completion().is_none());
    view.notification(&old, true, TrayEvent::Command).is_some()
}

#[test]
fn failed_watcher_and_lost_completion_do_not_strand_f5() {
    let dir = tempfile::tempdir().unwrap();
    let ev = event().unwrap();
    let updates = Updates::default();
    let mut view = manager();
    // Missing directories and a failed UPDATE delivery stop the real loop.
    updates.watch(
        Sources::new(dir.path(), &ev),
        || json!({"enabled":false}),
        || false,
    );
    assert!(*updates.reader.lock().unwrap() == Reader::Unavailable);
    let mut reads = 0;
    for disabled in [false, true] {
        start_refresh(&mut view, &updates);
        assert!(!updates.needs_completion(&view, WM_KEYDOWN));
        // Neither a wake nor a directory signal. Lose the first DONE entirely.
        let posted = updates.complete(
            "check",
            Ok(Value::Null),
            false,
            || {
                reads += 1;
                snapshot(disabled)
            },
            || disabled,
        );
        assert_eq!(posted, disabled);
        assert!(updates.needs_completion(&view, WM_KEYDOWN));
        assert!(!updates.needs_completion(&view, DONE));
        assert_eq!(receive(&mut view, &updates), !disabled);
        assert_eq!(view.data, snapshot(disabled));
        assert!(!updates.needs_completion(&view, WM_KEYDOWN));
    }
    assert_eq!(reads, 2);
}

#[test]
fn a_lost_done_keeps_a_failed_pause_and_only_one_notice() {
    let updates = Updates::default();
    let mut view = manager();
    assert!(view.begin_command("pause"));
    updates.begin_command();
    let data = view.data.clone();
    assert!(!updates.complete("pause", Err("TASK"), false, || data.clone(), || false));
    assert!(updates.needs_completion(&view, UPDATE));
    assert!(receive(&mut view, &updates));
    assert_eq!(view.effective(), "pauseFailed");
    assert_eq!(view.detail_code(), Some("TASK"));
    let old = view.clone();
    assert!(updates.mailbox.lock().unwrap().publish(1, data));
    view.observe_at(updates.take_update(&view).unwrap(), 1_900_000_000);
    assert_eq!(view.notification(&old, true, TrayEvent::Update), None);
    assert_eq!(view.effective(), "pauseFailed");
    assert!(!updates.needs_completion(&view, WM_KEYDOWN));
}

#[test]
fn missing_wake_and_unanswered_wake_both_allow_local_cleanup() {
    for registered in [false, true] {
        let updates = Updates::default();
        if registered {
            updates.wake.set(event().unwrap()).unwrap();
        }
        // The event is absent or nobody is left to acknowledge it.
        *updates.reader.lock().unwrap() = Reader::Waiting;
        let mut view = View {
            data: json!({"enabled":false,"pausePending":true}),
            ..View::default()
        };
        let op = view.refresh_op();
        assert_eq!(op, "finishPause");
        assert!(view.begin_command(op));
        updates.begin_command();
        updates.complete(
            op,
            Ok(Value::Null),
            false,
            || json!({"enabled":false}),
            || false,
        );
        assert!(updates.needs_completion(&view, WM_KEYDOWN));
        assert!(!receive(&mut view, &updates));
        assert!(!view.on() && !view.cleanup_pending());
        start_refresh(&mut view, &updates);
    }
}

#[test]
fn a_slow_earlier_read_neither_blocks_nor_overwrites_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let updates = Updates::default();
    updates.wake.set(event().unwrap()).unwrap();
    let mut view = manager();
    let (started, waiting) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let timeout = Duration::from_secs(3);
    thread::scope(|scope| {
        let u = &updates;
        let root = dir.path();
        let reader = scope.spawn(move || {
            let mut reads = 0;
            let sources = Sources::new(root, u.wake.get().unwrap());
            u.watch(
                sources,
                || {
                    reads += 1;
                    if reads == 1 {
                        started.send(()).unwrap();
                        resume.recv_timeout(timeout).unwrap();
                        json!({"enabled":false})
                    } else {
                        snapshot(true)
                    }
                },
                || false,
            );
            reads
        });
        waiting.recv_timeout(timeout).unwrap();
        start_refresh(&mut view, &updates);
        updates.complete("check", Ok(Value::Null), false, || snapshot(false), || true);
        assert!(receive(&mut view, &updates));
        assert_eq!(view.data, snapshot(false));
        assert!(updates.request());
        release.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), 2);
        assert_eq!(updates.take_update(&view), Some(snapshot(true)));
    });
}

#[test]
fn delayed_updates_cannot_reverse_a_command_or_repeat_a_notice() {
    for update_first in [true, false] {
        for publish_before_done in [true, false] {
            let updates = Updates::default();
            let mut view = manager();
            let publish = |epoch, data| updates.mailbox.lock().unwrap().publish(epoch, data);
            assert!(publish(0, json!({"enabled":false})));
            start_refresh(&mut view, &updates);
            assert!(updates.take_update(&view).is_none());
            updates.complete("check", Ok(Value::Null), false, || snapshot(false), || true);
            if publish_before_done {
                // Drop one UPDATE. A later real change must still wake the UI.
                assert!(publish(1, snapshot(false)));
                assert!(publish(1, snapshot(true)));
            }
            if update_first {
                assert!(updates.take_update(&view).is_none());
            }
            assert!(!publish(0, Value::Null));
            assert!(receive(&mut view, &updates));
            assert_eq!(view.data, snapshot(publish_before_done));
            if !publish_before_done {
                assert!(publish(1, snapshot(true)));
                let old = view.clone();
                view.observe_at(updates.take_update(&view).unwrap(), 1_900_000_000);
                assert_eq!(view.notification(&old, true, TrayEvent::Update), None);
            }
            assert!(!publish(0, Value::Null));
            assert!(updates.take_update(&view).is_none());
            assert_eq!(view.data, snapshot(true));
        }
    }
}

#[test]
fn pending_writes_are_folded_but_writes_during_the_read_survive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    fs::create_dir(&path).unwrap();
    for case in ["no write", "own write", "during", "after", "explicit"] {
        let updates = Updates::default();
        updates.wake.set(event().unwrap()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut view = manager();
        let timeout = Duration::from_secs(3);
        let newer = matches!(case, "during" | "after" | "explicit");
        thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut reads = 0;
                let sources = Sources::new(dir.path(), updates.wake.get().unwrap());
                updates.watch(
                    sources,
                    || {
                        reads += 1;
                        snapshot(true)
                    },
                    || tx.send(()).is_ok(),
                );
                reads
            });
            rx.recv_timeout(timeout).unwrap();
            let until = Instant::now() + timeout;
            while *updates.reader.lock().unwrap() != Reader::Waiting && Instant::now() < until {
                thread::yield_now();
            }
            start_refresh(&mut view, &updates);
            let worker_reads = scope
                .spawn(|| {
                    let mut reads = 0;
                    let policy = path.join("policy.json");
                    if case != "no write" {
                        fs::write(&policy, b"own change").unwrap();
                    }
                    updates.complete(
                        "check",
                        Ok(Value::Null),
                        false,
                        || {
                            reads += 1;
                            if case == "during" {
                                for i in 0..8 {
                                    if i == 7 {
                                        // A slow query can span more than one debounce window.
                                        thread::sleep(Duration::from_millis(180));
                                    }
                                    fs::write(&policy, [i]).unwrap();
                                }
                            } else if case == "explicit" {
                                updates.request();
                            }
                            snapshot(false)
                        },
                        || {
                            if case == "after" {
                                fs::write(&policy, b"later change").unwrap();
                            }
                            true
                        },
                    );
                    reads
                })
                .join()
                .unwrap();
            let quiet = Duration::from_millis(240);
            let changed = rx.recv_timeout(if newer { timeout } else { quiet }).is_ok();
            let extra = changed && rx.recv_timeout(quiet).is_ok();
            let done = updates.take_completion();
            // Stop on the next post. Exclude startup and this final explicit read.
            drop(rx);
            updates.request();
            let passive_reads = reader.join().unwrap() - 2;
            assert_eq!((changed, extra), (newer, false), "{case}");
            assert_eq!(
                worker_reads + passive_reads,
                1 + usize::from(newer),
                "{case}"
            );
            assert_eq!(done.unwrap().data, snapshot(newer), "{case}");
        });
    }
}
