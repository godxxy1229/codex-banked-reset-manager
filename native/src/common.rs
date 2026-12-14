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
pub fn read(p: &Path) -> R<Value> {
    serde_json::from_slice(&fs::read(p).map_err(|_| "READ")?).map_err(|_| "JSON")
}
pub fn atomic(p: &Path, bytes: &[u8]) -> R<()> {
    let parent = p.parent().ok_or("PATH")?;
    fs::create_dir_all(parent).map_err(|_| "WRITE")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| "WRITE")?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| "WRITE")?;
    tmp.persist(p).map_err(|_| "WRITE")?;
    Ok(())
}
pub fn save(p: &Path, v: &Value) -> R<()> {
    atomic(p, &serde_json::to_vec_pretty(v).map_err(|_| "JSON")?)
}
pub fn text<'a>(v: &'a Value, k: &str) -> R<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("SHAPE")
}
pub fn log(event: &str, code: &str) {
    if let Ok(r) = root() {
        let p = r.join("logs");
        let _ = fs::create_dir_all(&p);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(p.join("native.jsonl"))
        {
            let _ = writeln!(
                f,
                "{}",
                serde_json::json!({"atUtc":utc(now()),"event":event,"code":code})
            );
        }
    }
}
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
