//! One reader for state changes and explicit refreshes. Never watch logs or backups.
use super::{UPDATE, read_view};
use crate::common::*;
use serde_json::Value;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr::null,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*, Storage::FileSystem::*, System::Threading::*,
    UI::WindowsAndMessaging::PostMessageW,
};

static WAKE: OnceLock<OwnedHandle> = OnceLock::new();
static MAILBOX: Mutex<Mailbox> = Mutex::new(Mailbox {
    epoch: 0,
    latest: None,
});

struct Mailbox {
    epoch: u64,
    latest: Option<Value>,
}
impl Mailbox {
    fn publish(&mut self, epoch: u64, value: Value) -> bool {
        self.epoch == epoch && self.latest.replace(value).is_none()
    }
    fn invalidate(&mut self) {
        self.epoch += 1;
        self.latest = None;
    }
}
pub(super) fn take() -> Option<Value> {
    MAILBOX.lock().unwrap().latest.take()
}
pub(super) fn invalidate() {
    MAILBOX.lock().unwrap().invalidate();
}
pub(super) fn request() {
    if let Some(event) = WAKE.get() {
        unsafe {
            SetEvent(event.as_raw_handle());
        }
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
pub(super) fn start(h: HWND) -> R<()> {
    let root = root()?;
    WAKE.set(event()?).map_err(|_| "UI")?;
    let hwnd = h as usize;
    std::thread::Builder::new()
        .spawn(move || {
            let mut sources = Sources::new(&root, WAKE.get().unwrap());
            // First read closes the gap between startup and registration.
            loop {
                let epoch = MAILBOX.lock().unwrap().epoch;
                let data = read_view();
                let post = MAILBOX.lock().unwrap().publish(epoch, data);
                if post && unsafe { PostMessageW(hwnd as _, UPDATE, 0, 0) } == 0 {
                    break;
                }
                if !sources.changed() {
                    break;
                }
            }
        })
        .map_err(|_| "UI")?;
    Ok(())
}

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
        let mut m = Mailbox {
            epoch: 0,
            latest: None,
        };
        assert!(m.publish(0, json!(1)));
        assert!(!m.publish(0, json!(2)));
        assert_eq!(m.latest, Some(json!(2)));
        m.invalidate();
        assert!(!m.publish(0, json!(3)));
        assert!(m.latest.is_none());
        assert!(m.publish(1, json!(4)));
    }
}
