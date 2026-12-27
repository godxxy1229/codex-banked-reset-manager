//! Passive state changes and explicit refreshes. Never watch logs or backups.
use super::{Completion, DONE, UPDATE, View, notify, read_view};
use crate::common::*;
use serde_json::Value;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr::null,
    sync::{Condvar, LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*, System::Threading::*};

pub(super) static UPDATES: LazyLock<Updates> = LazyLock::new(Updates::default);

#[derive(Default)]
pub(super) struct Updates {
    mailbox: Mutex<Mailbox>,
    // Background threads only. The UI never waits for a status read.
    reader: Mutex<Reader>,
    drained: Condvar,
    wake: OnceLock<OwnedHandle>,
}
#[derive(Default, PartialEq)]
enum Reader {
    #[default]
    Unavailable, // Reading, not started, or stopped
    Waiting,
    DrainRequested,
}
#[derive(Default)]
struct Mailbox {
    epoch: u64,
    deferred: bool,
    latest: Option<Value>,
    done: Option<Completion>,
}
impl Mailbox {
    fn publish(&mut self, epoch: u64, value: Value) -> bool {
        if self.epoch != epoch || self.deferred {
            return false;
        }
        // A lost UPDATE must not suppress the next wake indefinitely.
        self.latest = Some(value);
        true
    }
    fn invalidate(&mut self) {
        self.epoch += 1;
        self.deferred = true;
        self.latest = None;
    }
}
impl Updates {
    pub(super) fn take_update(&self, view: &View) -> Option<Value> {
        // UPDATE can arrive before DONE. Leave its data for take_completion.
        if view.busy || view.setup || view.preview {
            return None;
        }
        self.mailbox.lock().unwrap().latest.take()
    }
    pub(super) fn begin_command(&self) {
        self.mailbox.lock().unwrap().invalidate();
    }
    pub(super) fn request(&self) -> bool {
        self.wake
            .get()
            .is_some_and(|event| unsafe { SetEvent(event.as_raw_handle()) != 0 })
    }
    fn command_snapshot(&self, read: impl FnOnce() -> Value) -> Value {
        // Give an idle watcher a chance to fold pending writes into this read.
        // Never wait for a passive status query or depend on a successful wake.
        let mut reader = self.reader.lock().unwrap();
        if *reader == Reader::Waiting && self.request() {
            *reader = Reader::DrainRequested;
            (reader, _) = self
                .drained
                .wait_timeout_while(reader, Duration::from_millis(10), |state| {
                    *state == Reader::DrainRequested
                })
                .unwrap();
            if *reader == Reader::DrainRequested {
                *reader = Reader::Waiting;
            }
        }
        // Hold only the background gate. A subsequent passive sample must start
        // after this one, even if it reaches the UI before DONE.
        let data = read();
        self.mailbox.lock().unwrap().deferred = false;
        drop(reader);
        data
    }
    pub(super) fn complete(
        &self,
        op: &'static str,
        result: R<Value>,
        setup: bool,
        read: impl FnOnce() -> Value,
        post: impl FnOnce() -> bool,
    ) -> bool {
        let data = if setup || op == "uninstall" && result.is_ok() {
            Value::Null
        } else {
            self.command_snapshot(read)
        };
        self.mailbox.lock().unwrap().done = Some(Completion { op, result, data });
        post()
    }
    pub(super) fn needs_completion(&self, view: &View, message: u32) -> bool {
        view.busy && message != DONE && self.mailbox.lock().unwrap().done.is_some()
    }
    pub(super) fn take_completion(&self) -> Option<Completion> {
        let mut m = self.mailbox.lock().unwrap();
        let mut done = m.done.take()?;
        // Only a read started after the worker's snapshot can be in this slot.
        if let Some(newer) = m.latest.take() {
            done.data = newer;
        }
        Some(done)
    }
}
fn event() -> R<OwnedHandle> {
    let handle = unsafe { CreateEventW(null(), 0, 0, null()) };
    check(!handle.is_null(), "UI")?;
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

// Slot zero is the borrowed auto-reset event. The other slots have their own
// close API and are always rearmed before reading, even during a burst.
struct Sources(Vec<HANDLE>);
impl Sources {
    fn new(root: &Path, event: &OwnedHandle) -> Self {
        let mut handles = vec![event.as_raw_handle()];
        for dir in ["state", "manifests", "runners"] {
            let path = wide(&root.join(dir).to_string_lossy());
            let h = unsafe {
                FindFirstChangeNotificationW(
                    path.as_ptr(),
                    0,
                    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
                )
            };
            if h != INVALID_HANDLE_VALUE {
                handles.push(h);
            }
        }
        Self(handles)
    }
    fn wait(&mut self, timeout: u32) -> Option<usize> {
        let index =
            unsafe { WaitForMultipleObjects(self.0.len() as u32, self.0.as_ptr(), 0, timeout) }
                as usize;
        let handle = *self.0.get(index)?;
        if index != 0 && unsafe { FindNextChangeNotification(handle) } == 0 {
            unsafe {
                FindCloseChangeNotification(self.0.swap_remove(index));
            }
        }
        Some(index)
    }
    fn changed(&mut self) -> bool {
        match self.wait(INFINITE) {
            None => return false,
            Some(0) => return true,
            _ => {}
        }
        // Bound latency even under continuous writes. Explicit requests win.
        let until = Instant::now() + Duration::from_millis(120);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            if !matches!(self.wait(left.as_millis() as u32), Some(1..)) {
                break;
            }
        }
        true
    }
    fn drain(&mut self) {
        // A slow command can span several debounce windows. Fold signals
        // already present before the next read, with a bound for busy folders.
        for _ in 0..2 * self.0.len() {
            if self.wait(0).is_none() {
                break;
            }
        }
    }
}
impl Drop for Sources {
    fn drop(&mut self) {
        for &h in &self.0[1..] {
            unsafe {
                FindCloseChangeNotification(h);
            }
        }
    }
}
impl Updates {
    fn watch(
        &self,
        mut sources: Sources,
        mut read: impl FnMut() -> Value,
        mut post: impl FnMut() -> bool,
    ) {
        // First read closes the gap between startup and registration.
        loop {
            let epoch = {
                let mut reader = self.reader.lock().unwrap();
                // Only this long-lived thread rearms directory notifications.
                sources.drain();
                if *reader == Reader::DrainRequested {
                    self.drained.notify_one();
                }
                *reader = Reader::Unavailable;
                let m = self.mailbox.lock().unwrap();
                (!m.deferred).then_some(m.epoch)
            };
            if let Some(epoch) = epoch {
                let data = read();
                let send = self.mailbox.lock().unwrap().publish(epoch, data);
                if send && !post() {
                    return;
                }
            }
            *self.reader.lock().unwrap() = Reader::Waiting;
            if !sources.changed() {
                *self.reader.lock().unwrap() = Reader::Unavailable;
                self.drained.notify_one();
                return;
            }
        }
    }
}
pub(super) fn start(h: HWND) -> R<()> {
    let root = root()?;
    UPDATES.wake.set(event()?).map_err(|_| "UI")?;
    let hwnd = h as usize;
    std::thread::Builder::new()
        .spawn(move || {
            let sources = Sources::new(&root, UPDATES.wake.get().unwrap());
            UPDATES.watch(sources, read_view, || notify(hwnd as _, UPDATE));
        })
        .map_err(|_| "UI")?;
    Ok(())
}

#[cfg(test)]
#[path = "refresh_tests.rs"]
mod refresh_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    #[test]
    fn only_state_changes_wake_reader() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["state", "manifests", "runners", "logs", "backups"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let ev = event().unwrap();
        let mut sources = Sources::new(root, &ev);
        for i in 0..20 {
            fs::write(root.join("logs/app.log"), [i]).unwrap();
            fs::write(root.join("backups/copy"), [i]).unwrap();
        }
        assert_eq!(sources.wait(100), None);
        for name in [
            "state/policy.json",
            "state/migration.json",
            "manifests/job.json.cancel",
            "runners/app.exe",
        ] {
            fs::write(root.join(name), b"change").unwrap();
            assert!(matches!(sources.wait(1500), Some(1..)), "{name}");
            while sources.wait(10).is_some() {}
        }
        unsafe {
            SetEvent(ev.as_raw_handle());
        }
        assert_eq!(sources.wait(100), Some(0));
    }
    #[test]
    fn newest_read_wins_and_old_commands_cannot_overwrite_it() {
        let mut m = Mailbox::default();
        assert!(m.publish(0, json!(1)));
        assert!(m.publish(0, json!(2)));
        assert_eq!(m.latest, Some(json!(2)));
        m.invalidate();
        assert!(!m.publish(0, json!(3)));
        assert!(m.latest.is_none());
        assert!(!m.publish(1, json!(4)));
        m.deferred = false;
        assert!(m.publish(1, json!(4)));
    }
}
