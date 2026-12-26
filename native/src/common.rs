use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};

pub type R<T> = Result<T, &'static str>;
pub fn check(ok: bool, err: &'static str) -> R<()> {
    if ok { Ok(()) } else { Err(err) }
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
pub fn string(p: &Path) -> R<&str> {
    p.to_str().ok_or("PATH")
}
pub fn env(name: &str) -> R<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("PATH")
}
#[cfg(test)]
thread_local! {pub static TEST_ROOT:std::cell::RefCell<Option<PathBuf>>=const{std::cell::RefCell::new(None)};}
pub fn root() -> R<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_ROOT.with_borrow(Clone::clone) {
        return Ok(path);
    }
    Ok(env("LOCALAPPDATA")?.join("CodexResetCredit"))
}
pub fn exe() -> R<PathBuf> {
    std::env::current_exe().map_err(|_| "PATH")
}
pub fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}
pub fn utc(t: i64) -> String {
    OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|v| v.format(&Rfc3339).ok())
        .unwrap_or_default()
}
pub fn epoch(s: &str) -> R<i64> {
    OffsetDateTime::parse(s, &Rfc3339)
        .map(|d| d.unix_timestamp())
        .map_err(|_| "TIME_FORMAT")
}
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn hash(p: &Path) -> R<String> {
    hash_reader(File::open(p).map_err(|_| "BINARY")?)
}
pub fn hash_reader(mut f: impl Read) -> R<String> {
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h).map_err(|_| "BINARY")?;
    Ok(format!("{:x}", h.finalize()))
}
pub fn valid_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
// A v3/v4 manifest describes one job (roughly 1-2 KiB in the review
// fixtures). Leave room for escaped executable/home paths and legacy fields.
// Snapshots can include multiple task XML documents and have no such bound.
pub(crate) const MAX_MANIFEST_BYTES: usize = 256 * 1024;

fn live_manifest(p: &Path) -> bool {
    p.parent()
        .and_then(Path::file_name)
        .is_some_and(|dir| dir.eq_ignore_ascii_case("manifests"))
        && p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}
fn parse_manifest(reader: impl Read) -> R<Value> {
    let mut bytes = Vec::with_capacity(4096);
    reader
        .take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "READ")?;
    check(bytes.len() <= MAX_MANIFEST_BYTES, "MANIFEST_TOO_LARGE")?;
    serde_json::from_slice(&bytes).map_err(|_| "JSON")
}
pub(crate) fn read_manifest(p: &Path) -> R<Value> {
    parse_manifest(File::open(p).map_err(|_| "READ")?)
}
pub fn read(p: &Path) -> R<Value> {
    // Guard/controller also re-read the live file directly under their locks.
    if live_manifest(p) {
        return read_manifest(p);
    }
    serde_json::from_slice(&fs::read(p).map_err(|_| "READ")?).map_err(|_| "JSON")
}
pub fn atomic(p: &Path, bytes: &[u8]) -> R<()> {
    let parent = p.parent().ok_or("PATH")?;
    fs::create_dir_all(parent).map_err(|_| "WRITE")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| "WRITE")?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| "WRITE")?;
    replace(tmp, p, std::thread::sleep)
}
// Another process may briefly hold the file open, which Windows reports as
// access denied or a sharing violation. Nothing else is worth waiting for.
const REPLACE_LIMIT: Duration = Duration::from_secs(1);
const REPLACE_POLL: Duration = Duration::from_millis(20);

/// Moves the synced file into place, retrying the same file for a limited time.
/// The wait must not hide another writer, so any change to the destination ends it.
fn replace(tmp: tempfile::NamedTempFile, p: &Path, wait: impl FnMut(Duration)) -> R<()> {
    replace_from(tmp, p, stamp(p), wait)
}
fn replace_from(
    mut tmp: tempfile::NamedTempFile,
    p: &Path,
    before: R<Option<[u32; 7]>>,
    mut wait: impl FnMut(Duration),
) -> R<()> {
    let start = Instant::now();
    loop {
        let failed = match tmp.persist(p) {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        let held = matches!(
            failed.error.raw_os_error().map(|code| code as u32),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        );
        check(
            held && before.is_ok() && start.elapsed() < REPLACE_LIMIT,
            "WRITE",
        )?;
        wait(REPLACE_POLL);
        check(stamp(p) == before, "WRITE")?;
        tmp = failed.file;
    }
}
/// Volume, file index, size and last write of the destination, or None if it is missing.
/// Fails for a directory or read-only file, where waiting cannot help.
fn stamp(p: &Path) -> R<Option<[u32; 7]>> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    // Reading attributes alone does not conflict with any other open handle.
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(p)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("WRITE"),
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    check(
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0
            && info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_READONLY) == 0,
        "WRITE",
    )?;
    Ok(Some(file_stamp(&info)))
}
fn file_stamp(info: &BY_HANDLE_FILE_INFORMATION) -> [u32; 7] {
    [
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
        info.nFileSizeHigh,
        info.nFileSizeLow,
        info.ftLastWriteTime.dwHighDateTime,
        info.ftLastWriteTime.dwLowDateTime,
    ]
}
pub fn save(p: &Path, v: &Value) -> R<()> {
    let bytes = serde_json::to_vec_pretty(v).map_err(|_| "JSON")?;
    if live_manifest(p) {
        check(bytes.len() <= MAX_MANIFEST_BYTES, "MANIFEST_TOO_LARGE")?;
    }
    atomic(p, &bytes)
}
pub fn text<'a>(v: &'a Value, k: &str) -> R<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("SHAPE")
}
mod logs;
pub use logs::log;
pub fn hidden(p: &Path) -> Command {
    let mut c = Command::new(p);
    c.creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    c
}
pub fn output(cmd: &mut Command, timeout: u64) -> R<Vec<u8>> {
    let mut child = cmd.spawn().map_err(|_| "COMMAND")?;
    let pipe = child.stdout.take().ok_or("COMMAND")?;
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        pipe.take(65536).read_to_end(&mut b).map(|_| b)
    });
    let t = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                check(s.success(), "COMMAND")?;
                return reader.join().map_err(|_| "COMMAND")?.map_err(|_| "COMMAND");
            }
            Ok(None) if t.elapsed() < Duration::from_secs(timeout) => {
                std::thread::sleep(Duration::from_millis(30))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("COMMAND");
            }
        }
    }
}
// Lock byte zero, exactly like Python's msvcrt.locking. Closing the handle releases it.
pub fn lock(path: &Path) -> R<File> {
    use std::os::windows::io::AsRawHandle;
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| "LOCK")?;
    let mut ov = unsafe { std::mem::zeroed() };
    check(
        unsafe {
            LockFileEx(
                f.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut ov,
            )
        } != 0,
        "BUSY",
    )?;
    Ok(f)
}
pub fn local(t: i64) -> R<SYSTEMTIME> {
    let n = OffsetDateTime::from_unix_timestamp(t).map_err(|_| "TIME_FORMAT")?;
    let z = SYSTEMTIME {
        wYear: n.year() as _,
        wMonth: n.month() as _,
        wDay: n.day() as _,
        wHour: n.hour() as _,
        wMinute: n.minute() as _,
        wSecond: n.second() as _,
        wDayOfWeek: 0,
        wMilliseconds: 0,
    };
    let mut out = z;
    check(
        unsafe {
            windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime(
                std::ptr::null(),
                &z,
                &mut out,
            )
        } != 0,
        "TIME_FORMAT",
    )?;
    Ok(out)
}
/// Opens a file the way Python's open() does, without allowing it to be replaced.
#[cfg(test)]
pub fn hold(p: &Path, write: bool) -> File {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .write(write)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(p)
        .unwrap()
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    #[test]
    fn manifest_reader_stops_at_the_first_excess_byte() {
        let mut bytes = std::io::Cursor::new(vec![b'{'; MAX_MANIFEST_BYTES * 4]);
        assert_eq!(parse_manifest(&mut bytes), Err("MANIFEST_TOO_LARGE"));
        assert_eq!(bytes.position(), MAX_MANIFEST_BYTES as u64 + 1);
        struct Failed;
        impl Read for Failed {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("read interrupted"))
            }
        }
        let partial = b"{}".as_slice().chain(Failed);
        assert_eq!(parse_manifest(partial), Err("READ"));
    }

    #[test]
    fn only_live_manifests_have_the_job_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("manifests/managed-test.json");
        let oversized = Value::String("x".repeat(MAX_MANIFEST_BYTES));
        save(&file, &Value::Null).unwrap();
        assert_eq!(save(&file, &oversized), Err("MANIFEST_TOO_LARGE"));
        assert_eq!(read(&file), Ok(Value::Null));
        fs::write(&file, oversized.to_string()).unwrap();
        assert_eq!(read(&file), Err("MANIFEST_TOO_LARGE"));
        for path in [
            "backups/id/snapshot.json",
            "backups/id/2",
            "state/migration.json",
        ] {
            let backup = dir.path().join(path);
            save(&backup, &oversized).unwrap();
            assert_eq!(read(&backup).unwrap(), oversized);
        }
    }
}

/// Real file handles in a temporary directory.
#[cfg(test)]
mod replace_tests {
    use super::*;
    const HELD: Duration = Duration::from_millis(150);

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.json");
        fs::write(&file, "old").unwrap();
        (dir, file)
    }
    // A failed or finished write leaves no temporary file behind.
    fn only_entry(dir: &tempfile::TempDir) -> bool {
        fs::read_dir(dir.path()).unwrap().count() == 1
    }

    #[test]
    fn a_brief_reader_only_delays_the_write() {
        let (dir, file) = fixture();
        let start = Instant::now();
        let reader = hold(&file, false);
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(HELD);
                drop(reader);
            });
            atomic(&file, b"new").unwrap();
        });
        assert!(start.elapsed() >= HELD);
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert!(only_entry(&dir));
        // Rust's own readers share deletion, which some Windows versions still refuse.
        let reader = File::open(&file).unwrap();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(HELD);
                drop(reader);
            });
            atomic(&file, b"newer").unwrap();
        });
        assert_eq!(fs::read(&file).unwrap(), b"newer");
        assert!(only_entry(&dir));
    }

    #[test]
    fn a_lasting_reader_fails_the_write_and_keeps_the_original() {
        let (dir, file) = fixture();
        let reader = hold(&file, false);
        let start = Instant::now();
        assert_eq!(atomic(&file, b"new"), Err("WRITE"));
        assert!(start.elapsed() >= REPLACE_LIMIT);
        assert!(start.elapsed() < REPLACE_LIMIT * 10);
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(only_entry(&dir));
        drop(reader);
        atomic(&file, b"new").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
    }

    #[test]
    fn a_retry_never_overwrites_another_update() {
        let (dir, file) = fixture();
        let mut tmp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        tmp.write_all(b"new").unwrap();
        tmp.as_file().sync_all().unwrap();
        let mut writer = Some(hold(&file, true));
        // Update only after the first sharing violation, even on a slow disk.
        let result = replace(tmp, &file, |_| {
            let mut handle = writer.take().expect("unexpected second retry");
            handle.write_all(b"other update").unwrap();
        });
        assert!(writer.is_none(), "the first replace must have been blocked");
        assert_eq!(result, Err("WRITE"));
        assert_eq!(fs::read(&file).unwrap(), b"other update");
        assert!(only_entry(&dir));
        // A replacement with identical content is still a different file.
        let before = stamp(&file).unwrap();
        assert!(before.is_some() && stamp(&file).unwrap() == before);
        atomic(&file, b"other update").unwrap();
        assert_ne!(stamp(&file).unwrap(), before);
    }

    #[test]
    fn permanent_refusals_are_not_retried() {
        let (dir, file) = fixture();
        assert_eq!(stamp(&dir.path().join("missing")), Ok(None));
        assert_eq!(stamp(dir.path()), Err("WRITE"));
        let original = fs::metadata(&file).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&file, readonly).unwrap();
        let refused = (stamp(&file), atomic(&file, b"new"));
        fs::set_permissions(&file, original).unwrap();
        assert_eq!(refused, (Err("WRITE"), Err("WRITE")));
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(only_entry(&dir));
    }
}
