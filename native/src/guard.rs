use crate::{
    clock::Clock,
    common::*,
    controller::{REMOVED, barrier},
    model::*,
    server::{self, Credit, Outcome, Server, earliest},
    tasks::{SYNC, Tasks},
};
use serde_json::Value;
use std::{
    fs::File,
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

// The task starts at t-525 and nothing may be sent from t-15 onwards.
const WAIT_LIMIT: Duration = Duration::from_secs(510);
const POLL: Duration = Duration::from_millis(250);
// Seconds between attempts that failed before anything was sent.
const RETRY_DELAYS: [u64; 5] = [2, 5, 10, 20, 30];
// Milliseconds between saves of the same final state.
const SAVE_DELAYS: [u64; 5] = [250, 500, 1000, 2000, 4000];

// A transient sync error does not invalidate an existing reservation.
pub(crate) fn transient_sync_error(code: &str) -> bool {
    matches!(code, "TIME" | "RPC" | "LOST" | "COMMAND")
}

fn permitted(p: &Value) -> R<()> {
    check(p["enabled"] == true, "CANCELLED")?;
    check(
        p["blocked"].is_null()
            || p["blocked"]["code"]
                .as_str()
                .is_some_and(transient_sync_error),
        "BLOCKED",
    )
}
fn allowed(j: &Job, tasks: &Tasks, live: bool) -> R<Value> {
    let p = load()?;
    check(!j.cancelled(), "CANCELLED")?;
    permitted(&p)?;
    check(
        Job::from(&p)?.is_some_and(|v| v.path == j.path && v.data == j.data),
        "JOB",
    )?;
    inventory(tasks, Some(j))?;
    let bin = exe()?;
    tasks.get(SYNC)?.verify(&bin, None, None)?;
    // A pause writes its cancel record first and then disables the task.
    j.verify(tasks, &bin)
        .map_err(|code| if j.cancelled() { "CANCELLED" } else { code })?;
    check(!live || tasks.get(&j.name)?.running, "NOT_SCHEDULED")?;
    Ok(p)
}
fn next(t: i64, current: i64) -> i64 {
    let base = t - 300;
    base + ((current - base).max(0) / 15 + 1) * 15
}
fn window(t: i64, current: i64) -> bool {
    current >= t - 300 && current < t - 15
}
#[derive(Debug, PartialEq)]
enum Decision {
    Success,
    NextSlot,
    Replay(i64),
}
fn classify(outcome: R<Outcome>, retries: i64) -> R<Decision> {
    match outcome {
        Ok(Outcome::Success) => Ok(Decision::Success),
        Ok(Outcome::Empty) if retries == 0 => Ok(Decision::NextSlot),
        Err("LOST") if retries < 2 => Ok(Decision::Replay(2 * (retries + 1))),
        Ok(Outcome::Denied) => Err("NO_CREDIT"),
        Ok(Outcome::Empty) => Err("UNCONFIRMED"),
        Err(e) => Err(e),
    }
}
/// Everything a dispatch touches outside the job, so tests can count each request.
trait Io {
    type Session;
    fn allowed(&mut self, j: &Job, live: bool) -> R<Value>;
    fn policy(&mut self) -> R<Value>;
    fn sample(&mut self) -> R<()>;
    fn current(&mut self) -> R<i64>;
    fn wait(&mut self, until: i64, cancel: &dyn Fn() -> bool) -> R<()>;
    fn open(&mut self, pin: &Value) -> R<Self::Session>;
    fn list(&mut self, s: &mut Self::Session, account: &str) -> R<Vec<Credit>>;
    /// Ends the session, whatever the response was.
    fn consume(&mut self, s: Self::Session, c: &Credit, target: &Value, key: Uuid) -> R<Outcome>;
    fn disable(&mut self, j: &Job) -> R<()>;
    fn finish(&mut self, j: &mut Job, state: &str, reason: &str, sent: bool) -> R<()> {
        j.finish(state, reason, sent)
    }
    fn local(&self) -> i64 {
        now()
    }
    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time)
    }
}
struct Live<'a> {
    tasks: &'a Tasks,
    clock: Option<Clock>,
}
impl Io for Live<'_> {
    type Session = Server;
    fn allowed(&mut self, j: &Job, live: bool) -> R<Value> {
        allowed(j, self.tasks, live)
    }
    fn policy(&mut self) -> R<Value> {
        load()
    }
    fn sample(&mut self) -> R<()> {
        self.clock = Some(Clock::sample()?);
        Ok(())
    }
    fn current(&mut self) -> R<i64> {
        self.clock.as_ref().ok_or("TIME")?.current()
    }
    fn wait(&mut self, until: i64, cancel: &dyn Fn() -> bool) -> R<()> {
        self.clock.as_mut().ok_or("TIME")?.wait(until, cancel)
    }
    fn open(&mut self, pin: &Value) -> R<Server> {
        server::open(pin)
    }
    fn list(&mut self, s: &mut Server, account: &str) -> R<Vec<Credit>> {
        Ok(s.list(Some(account))?.1)
    }
    fn consume(&mut self, mut s: Server, c: &Credit, target: &Value, key: Uuid) -> R<Outcome> {
        s.consume(c, target, key, 12000)
    }
    fn disable(&mut self, j: &Job) -> R<()> {
        self.tasks.disable(&j.name)
    }
}
/// Only the read-only steps named here can mark a failure as transient.
/// Every other error, including any identity mismatch, is final.
struct Fault {
    code: &'static str,
    transient: bool,
}
impl From<&'static str> for Fault {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            transient: false,
        }
    }
}
const CLOCK: &[&str] = &["TIME"];
const CONNECT: &[&str] = &["LOST", "COMMAND"];
const LIST: &[&str] = &["LOST", "RPC"];
fn brief<T>(result: R<T>, codes: &[&str]) -> Result<T, Fault> {
    result.map_err(|code| Fault {
        code,
        transient: codes.contains(&code),
    })
}
/// The final state and reason of a dispatch that was decided without an error.
type End = (&'static str, &'static str);
// A lost response stays uncertain after the window closes.
fn closed(retries: i64) -> Result<End, Fault> {
    check(retries == 0, "LOST")?;
    Ok(("NO_ACTION", "CUTOFF"))
}
fn attempt(io: &mut impl Io, j: &mut Job, live: bool, sent: &mut bool) -> Result<End, Fault> {
    let p = io.allowed(j, live)?;
    check(j.armed(), "NOT_ARMED")?;
    let account = text(&p, "accountEmailSha256")?;
    let pin = &p["approvedCli"];
    let target = j.data["target"].clone();
    brief(io.sample(), CLOCK)?;
    if live {
        let cancel = || j.cancelled() || marker().is_ok_and(|p| p.exists());
        brief(io.wait(j.t - 300, &cancel), CLOCK)?;
    }
    let key = Uuid::new_v4();
    let mut selected = None;
    let mut retries = 0;
    loop {
        if live && brief(io.current(), CLOCK)? >= j.t - 15 {
            return closed(retries);
        }
        let mut client = brief(io.open(pin), CONNECT)?;
        brief(io.sample(), CLOCK)?;
        let final_rows = brief(io.list(&mut client, account), LIST)?;
        let policy = io.allowed(j, live)?;
        let at = brief(io.current(), CLOCK)?;
        check(
            !barrier(&mut policy.clone(), &final_rows, at)?,
            "QUARANTINE",
        )?;
        let present = final_rows
            .iter()
            .any(|v| v.target["creditIdSha256"] == target["creditIdSha256"]);
        if !*sent && !present {
            return Err(REMOVED.into());
        }
        if retries == 0 || present {
            check(
                earliest(&final_rows)?.is_some_and(|v| v.target == target),
                "TARGET",
            )?;
        }
        if retries == 0 {
            selected = final_rows.into_iter().find(|v| v.target == target);
        }
        let credit = selected.as_ref().ok_or("TARGET")?;
        let at = brief(io.current(), CLOCK)?;
        if !live {
            check(at < j.t - 15, "CUTOFF")?;
            return Ok(("CHECKED", ""));
        }
        if at < j.t - 300 {
            brief(io.wait(j.t - 300, &|| j.cancelled()), CLOCK)?;
            continue;
        }
        if !window(j.t, at) {
            return closed(retries);
        }
        // Durable before the request. A crash or power loss from here on reads as
        // indeterminate. Neither ID nor key can be reconstructed on restart.
        io.finish(j, "INDETERMINATE", "UNCONFIRMED", true)?;
        // Nothing has been sent by this pass yet, and no failure here is retried.
        let latest = io.policy()?;
        check(!j.cancelled(), "CANCELLED")?;
        permitted(&latest)?;
        check(latest == policy && read(&j.path)? == j.data, "JOB")?;
        if !window(j.t, io.current()?) {
            return closed(retries);
        }
        *sent = true;
        match classify(io.consume(client, credit, &target, key), retries)? {
            Decision::Success => return Ok(("SUCCEEDED", "")),
            Decision::NextSlot => {
                let slot = next(j.t, io.current()?);
                if slot >= j.t - 15 {
                    return Ok(("NO_ACTION", "NOTHING_TO_RESET"));
                }
                io.wait(slot, &|| j.cancelled())?;
            }
            Decision::Replay(delay) => {
                retries += 1;
                let until = io.current()? + delay;
                io.wait(until, &|| j.cancelled())?;
            }
        }
    }
}
/// Repeats a whole attempt while nothing has been sent, so every check runs again.
/// After the first request only the replay rules inside the attempt apply.
fn dispatch(io: &mut impl Io, j: &mut Job, live: bool, sent: &mut bool) -> R<End> {
    let mut delays = RETRY_DELAYS.iter();
    loop {
        let fault = match attempt(io, j, live, sent) {
            Ok(end) => return Ok(end),
            Err(fault) => fault,
        };
        check(live && !*sent && fault.transient, fault.code)?;
        let mut left = Duration::from_secs(*delays.next().ok_or(fault.code)?);
        log("guard", "RETRY");
        while !left.is_zero() {
            check(!j.cancelled(), "CANCELLED")?;
            check(!marker()?.exists(), "MIGRATION")?;
            // Local time can only end the retries. A send needs the corrected clock.
            let at = io.current().unwrap_or(io.local());
            check(at < j.t - 15, fault.code)?;
            io.sleep(POLL);
            left = left.saturating_sub(POLL);
        }
    }
}
// Ignores a cancel record, unlike Job::armed, so a paused job can still be retired.
fn unsent(j: &Job) -> bool {
    j.data["armed"] == true
        && j.data["state"] == "ARMED"
        && j.data["execution"]["phase"] == "preDispatch"
        && j.data["execution"]["result"].is_null()
}
/// True only for a pause of this very job. Any other stop is reported as a failure.
fn paused(j: &Job, policy: R<Value>) -> bool {
    let id = &j.data["jobId"];
    policy.is_ok_and(|p| p["enabled"] == false && p["currentJob"]["jobId"] == *id)
        || j.cancel_matches()
}
/// Repeats only the save of an outcome that is already decided.
fn settle(io: &mut impl Io, j: &mut Job, (state, reason): End, sent: bool) -> R<()> {
    let mut delays = SAVE_DELAYS.iter();
    loop {
        // A new write attempt must not overwrite a change that interrupted
        // the previous atomic replacement, even if our lock is still held.
        let result = read(&j.path).and_then(|disk| {
            check(disk == j.data, "JOB")?;
            io.finish(j, state, reason, sent)
        });
        match (result, delays.next()) {
            (Err("READ" | "WRITE"), Some(&ms)) => io.sleep(Duration::from_millis(ms)),
            (result, _) => return result,
        }
    }
}
/// Runs a live dispatch and records its outcome. The state follows from what was
/// sent and answered. The record on disk may still hold the state from before the send.
fn conclude(io: &mut impl Io, j: &mut Job) -> R<()> {
    check(unsent(j), "NOT_ARMED")?;
    let mut sent = false;
    let result = dispatch(io, j, true, &mut sent);
    let end = match result {
        Ok(end) => end,
        Err("CANCELLED") if !sent && paused(j, io.policy()) => ("DISARMED", "PAUSED"),
        Err(code) => (if sent { "INDETERMINATE" } else { "FAILED" }, code),
    };
    let saved = settle(io, j, end, sent);
    // The log and the disabled task must not depend on the save.
    log("guard", end.0);
    if let Err(code) = saved {
        log("guard", code);
    }
    let disabled = io.disable(j);
    result.map(drop).and(saved).and(disabled)
}
/// The validated job and both locks. Fields drop in order, so the manifest
/// lock is released before the dispatch lock.
struct Locked {
    job: Job,
    _manifest: File,
    _dispatch: File,
}
// These failures are permanent. A cancelled, finished or replaced job is never re-armed.
fn armed_job(p: &Value, file: &Path) -> R<Job> {
    let j = Job::from(p)?.ok_or("JOB")?;
    check(file == j.path, "JOB")?;
    check(!j.cancelled(), "CANCELLED")?;
    check(j.armed(), "NOT_ARMED")?;
    Ok(j)
}
/// Takes both locks or neither, and reads the policy and job only under the dispatch lock.
fn try_lock(file: &Path, load: &dyn Fn() -> R<Value>) -> R<Locked> {
    let dispatch = lock(&state("dispatch.lock")?)?;
    let p = load()?;
    let job = armed_job(&p, file)?;
    permitted(&p)?;
    let manifest = lock(&file.with_extension("json.lock"))?;
    check(read(file)? == job.data && job.armed(), "NOT_ARMED")?;
    Ok(Locked {
        job,
        _manifest: manifest,
        _dispatch: dispatch,
    })
}
/// Waits out another lock holder, such as a sync that overlaps the trigger.
/// Nothing is held between attempts, so pause and sync are never blocked.
/// Reads made without a lock can only end the wait. They never permit a dispatch.
fn wait_for_locks(file: &Path, load: &dyn Fn() -> R<Value>, limit: Duration) -> R<Locked> {
    let start = Instant::now();
    let mut waiting = false;
    let mut seen: Option<Job> = None;
    loop {
        if waiting {
            check(start.elapsed() < limit, "BUSY")?;
            if let Some(j) = &seen {
                check(now() < j.t - 15, "CUTOFF")?;
            }
        }
        match try_lock(file, load) {
            Err("BUSY") => {}
            result => return result,
        }
        if !waiting {
            waiting = true;
            log("guard", "WAITING");
        }
        check(!marker()?.exists(), "MIGRATION")?;
        if let Some(j) = &seen {
            check(!j.cancelled(), "CANCELLED")?;
        } else {
            match load().and_then(|p| armed_job(&p, file)) {
                Ok(j) => seen = Some(j),
                // The lock holder may be replacing the file right now.
                Err("READ") => {}
                Err(code) => return Err(code),
            }
        }
        // Local time only bounds the wait. dispatch() applies the corrected clock.
        if let Some(j) = &seen {
            check(now() < j.t - 15, "CUTOFF")?;
        }
        std::thread::sleep(POLL.min(limit.saturating_sub(start.elapsed())));
    }
}
fn prepare(file: &Path, live: bool) -> R<(Locked, Tasks)> {
    let locked = if live {
        wait_for_locks(file, &load, WAIT_LIMIT)?
    } else {
        try_lock(file, &load)?
    };
    let tasks = Tasks::open(false)?;
    if live {
        allowed(&locked.job, &tasks, true)?;
    }
    Ok((locked, tasks))
}
/// The controller leaves a paused job to the guard while the guard holds a lock.
/// If the locks are taken again by now, their holder is responsible for the job.
fn retire_paused(file: &Path, load: &dyn Fn() -> R<Value>) -> R<()> {
    let _dispatch = lock(&state("dispatch.lock")?)?;
    let p = load()?;
    let mut j = Job::from(&p)?.ok_or("JOB")?;
    let _manifest = lock(&file.with_extension("json.lock"))?;
    check(
        j.path == file && read(file)? == j.data && unsent(&j) && paused(&j, Ok(p)),
        "NOT_ARMED",
    )?;
    j.finish("DISARMED", "PAUSED", false)
}
pub fn run(file: &Path, live: bool) -> R<()> {
    let prepared = prepare(file, live);
    if live && let Err(code) = &prepared {
        log("guard", code);
        if *code == "CANCELLED" {
            let _ = retire_paused(file, &load);
        }
    }
    // Keep the whole Locked value. Its locks must outlive the final state write.
    let (mut locked, tasks) = prepared?;
    let mut io = Live {
        tasks: &tasks,
        clock: None,
    };
    if live {
        conclude(&mut io, &mut locked.job)
    } else {
        dispatch(&mut io, &mut locked.job, false, &mut false).map(drop)
    }
}
#[test]
fn ambiguity() {
    assert_eq!(classify(Err("LOST"), 0), Ok(Decision::Replay(2)));
    assert_eq!(classify(Err("LOST"), 1), Ok(Decision::Replay(4)));
    assert!(classify(Err("LOST"), 2).is_err());
    for n in 1..=2 {
        assert!(classify(Ok(Outcome::Denied), n).is_err());
        assert!(classify(Ok(Outcome::Empty), n).is_err());
        assert_eq!(classify(Ok(Outcome::Success), n), Ok(Decision::Success));
        assert!(classify(Err("PROTOCOL"), n).is_err());
    }
}
#[test]
fn dispatch_edges() {
    let t = 2000;
    assert!(!window(t, 1699));
    assert!(window(t, 1700));
    assert!(window(t, 1984));
    assert!(!window(t, 1985));
    assert_eq!(next(t, 1701), 1715);
    assert_eq!(next(t, 1769), 1775);
    assert_eq!(next(t, 1980), 1985)
}

#[cfg(test)]
mod sending;

/// Real byte-range locks in a temporary root. No scheduler, CLI or network.
#[cfg(test)]
mod contention {
    use super::*;
    use serde_json::json;
    use std::{path::PathBuf, thread};

    const LONG: Duration = Duration::from_secs(20);
    const HELD: Duration = Duration::from_millis(600);

    pub(super) struct Fixture {
        temp: tempfile::TempDir,
        pub(super) policy: Value,
        pub(super) job: Job,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            TEST_ROOT.with_borrow_mut(|r| *r = None);
        }
    }
    fn armed(p: &Value, id: &str, t: i64) -> Job {
        let target = json!({"creditIdSha256":digest(id.as_bytes()),"expiresAt":t,"grantedAt":1,"resetType":"codexRateLimits"});
        let mut j = Job::new(p, &target).unwrap();
        j.data["state"] = json!("ARMED");
        j.data["armed"] = json!(true);
        j.save().unwrap();
        j
    }
    impl Fixture {
        pub(super) fn new(expires_in: i64) -> Self {
            let temp = tempfile::tempdir().unwrap();
            TEST_ROOT.with_borrow_mut(|r| *r = Some(temp.path().into()));
            for name in ["state", "manifests"] {
                std::fs::create_dir(temp.path().join(name)).unwrap();
            }
            let mut policy = json!({"schemaVersion":2,"enabled":true,"blocked":null,"quarantine":[],"accountEmailSha256":"a".repeat(64),"nativeSha256":"b".repeat(64),"approvedCli":{"codexVersion":"test"}});
            let job = armed(&policy, "fake", now() + expires_in);
            job.bind(&mut policy);
            save(&temp.path().join("state/policy.json"), &policy).unwrap();
            Self { temp, policy, job }
        }
        pub(super) fn state(&self, name: &str) -> PathBuf {
            self.temp.path().join("state").join(name)
        }
        fn manifest_lock(&self) -> PathBuf {
            self.job.path.with_extension("json.lock")
        }
        pub(super) fn wait(&self, limit: Duration) -> R<Locked> {
            wait_for_locks(&self.job.path, &stored, limit)
        }
        /// Another holder applies `change` and then releases the dispatch lock.
        fn after(&self, change: impl FnOnce() + Send) -> R<Locked> {
            let held = lock(&self.state("dispatch.lock")).unwrap();
            thread::scope(|s| {
                s.spawn(move || {
                    thread::sleep(HELD);
                    change();
                    drop(held);
                });
                self.wait(LONG)
            })
        }
        pub(super) fn logged(&self) -> Vec<String> {
            std::fs::read_to_string(self.temp.path().join("logs/native.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap()["code"].to_string())
                .collect()
        }
    }
    // load() also requires the installed runner, which a test binary cannot be.
    pub(super) fn stored() -> R<Value> {
        read(&policy()?)
    }

    #[test]
    fn unlock_after_contention_admits_with_both_locks() {
        let f = Fixture::new(3600);
        let start = Instant::now();
        let locked = f.after(|| ()).unwrap();
        assert!(start.elapsed() >= HELD && start.elapsed() < LONG);
        assert_eq!(locked.job.data, f.job.data);
        for path in [f.state("dispatch.lock"), f.manifest_lock()] {
            assert_eq!(lock(&path).err(), Some("BUSY"));
        }
        drop(locked);
        for path in [f.state("dispatch.lock"), f.manifest_lock()] {
            assert!(lock(&path).is_ok());
        }
        assert_eq!(f.logged(), [r#""WAITING""#]);
        // Without contention there is no wait and nothing extra in the log.
        assert!(f.wait(Duration::ZERO).is_ok());
        assert_eq!(f.logged().len(), 1);
    }

    #[test]
    fn another_process_releases_the_lock_and_only_one_dispatch_is_admitted() {
        use std::io::Read;
        use std::process::Stdio;
        let f = Fixture::new(3600);
        let mut python = if let Some(bin) = std::env::var_os("CODEX_RESET_TEST_PYTHON") {
            hidden(Path::new(&bin))
        } else {
            let mut launcher = hidden(Path::new("py.exe"));
            launcher.arg("-3.13");
            launcher
        };
        // Match the legacy Python byte lock. Wait for the Rust lock attempt
        // before releasing it, including on slow CI workers.
        let mut child = python
            .args([
                "-I",
                "-B",
                "-c",
                r#"
import msvcrt, pathlib, sys, time
root = pathlib.Path(sys.argv[1])
with (root/'state'/'dispatch.lock').open('w+b') as f:
    msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 1)
    print('1', flush=True)
    end = time.monotonic() + 10
    while not (root/'logs'/'native.jsonl').exists() and time.monotonic() < end:
        time.sleep(0.02)
    time.sleep(1)
"#,
            ])
            .arg(f.temp.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        assert_eq!(ready, [b'1']);
        let result = f.wait(LONG);
        assert!(child.wait().unwrap().success());
        let mut acquired = result.unwrap();
        assert_eq!(f.logged().len(), 1);
        // Simulate the exact durable boundary before dispatch, then restart.
        acquired
            .job
            .finish("INDETERMINATE", "UNCONFIRMED", true)
            .unwrap();
        drop(acquired);
        assert_eq!(f.wait(LONG).err(), Some("NOT_ARMED"));
    }

    #[test]
    fn waiting_on_the_manifest_never_keeps_the_dispatch_lock() {
        let f = Fixture::new(3600);
        let dispatch = f.state("dispatch.lock");
        let manifest = lock(&f.manifest_lock()).unwrap();
        let locked = thread::scope(|s| {
            s.spawn(move || {
                thread::sleep(HELD);
                let start = Instant::now();
                let other = loop {
                    match lock(&dispatch) {
                        Err("BUSY") if start.elapsed() < LONG / 2 => {
                            thread::sleep(Duration::from_millis(5))
                        }
                        result => break result.unwrap(),
                    }
                };
                drop((manifest, other));
            });
            f.wait(LONG)
        });
        assert!(locked.is_ok());
    }

    #[test]
    fn cancel_ends_the_wait_while_the_lock_is_still_held() {
        let f = Fixture::new(3600);
        let _held = lock(&f.state("dispatch.lock")).unwrap();
        let start = Instant::now();
        let result = thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(HELD);
                f.job.cancel().unwrap();
            });
            f.wait(LONG)
        });
        assert_eq!(result.err(), Some("CANCELLED"));
        assert!(start.elapsed() < LONG);
        assert_eq!(read(&f.job.path).unwrap(), f.job.data);
    }

    #[test]
    fn cutoff_and_limit_end_the_wait_without_touching_the_job() {
        for (expires_in, limit, code) in [
            (17, LONG, "CUTOFF"),
            (10, LONG, "CUTOFF"),
            (3600, HELD, "BUSY"),
        ] {
            let f = Fixture::new(expires_in);
            let held = lock(&f.state("dispatch.lock")).unwrap();
            let start = Instant::now();
            assert_eq!(f.wait(limit).err(), Some(code));
            assert!(start.elapsed() < LONG);
            // Still armed and unsent, so the next sync can record it as missed.
            assert_eq!(read(&f.job.path).unwrap(), f.job.data);
            assert_eq!(stored().unwrap(), f.policy);
            drop(held);
            assert!(lock(&f.state("dispatch.lock")).is_ok());
        }
    }

    #[test]
    fn policy_is_checked_again_after_the_wait() {
        for (key, value, expected) in [
            ("enabled", json!(false), Some("CANCELLED")),
            ("blocked", json!({"code":"ACCOUNT"}), Some("BLOCKED")),
            ("blocked", json!({"code":"TIME"}), None),
            ("currentJob", Value::Null, Some("JOB")),
            ("jobBinding", json!("c".repeat(64)), Some("JOB_BINDING")),
        ] {
            let f = Fixture::new(3600);
            let mut p = f.policy.clone();
            p[key] = value;
            let file = f.state("policy.json");
            assert_eq!(f.after(|| save(&file, &p).unwrap()).err(), expected);
        }
    }

    #[test]
    fn superseded_job_is_not_admitted() {
        let f = Fixture::new(3600);
        let mut p = f.policy.clone();
        armed(&p, "next", now() + 7200).bind(&mut p);
        let file = f.state("policy.json");
        assert_eq!(f.after(|| save(&file, &p).unwrap()).err(), Some("JOB"));
    }

    #[test]
    fn sent_or_uncertain_job_is_never_admitted_again() {
        for (state, reason, posted) in [
            ("INDETERMINATE", "UNCONFIRMED", true),
            ("SUCCEEDED", "", true),
            ("NO_ACTION", "CUTOFF", false),
            ("DISARMED", "RECONCILED", false),
        ] {
            let f = Fixture::new(3600);
            let mut j = Job::from(&f.policy).unwrap().unwrap();
            let result = f.after(|| j.finish(state, reason, posted).unwrap());
            assert_eq!(result.err(), Some("NOT_ARMED"));
            assert_eq!(read(&f.job.path).unwrap()["state"], state);
        }
        // A record that still claims to be armed after a send is not trusted either.
        let f = Fixture::new(3600);
        let mut data = f.job.data.clone();
        data["execution"]["phase"] = json!("postDispatch");
        let result = f.after(|| save(&f.job.path, &data).unwrap());
        assert_eq!(result.err(), Some("NOT_ARMED"));
    }

    #[test]
    fn unreadable_policy_and_migration_fail_closed() {
        let f = Fixture::new(3600);
        let file = f.state("policy.json");
        std::fs::remove_file(&file).unwrap();
        // Unreadable during the wait is tolerated. Under the lock it is not.
        assert!(f.after(|| save(&file, &f.policy).unwrap()).is_ok());
        std::fs::remove_file(&file).unwrap();
        assert_eq!(f.after(|| ()).err(), Some("READ"));
        let held = lock(&f.state("dispatch.lock")).unwrap();
        assert_eq!(f.wait(HELD).err(), Some("BUSY"));
        save(&f.state("migration.json"), &json!({})).unwrap();
        assert_eq!(f.wait(LONG).err(), Some("MIGRATION"));
        drop(held);
    }

    #[test]
    fn only_live_runs_wait_and_log_the_reason() {
        let f = Fixture::new(3600);
        let _held = lock(&f.state("dispatch.lock")).unwrap();
        assert_eq!(run(&f.job.path, false), Err("BUSY"));
        assert!(f.logged().is_empty());
        // The fixture has no installed runner, so the first unlocked check fails.
        assert_eq!(run(&f.job.path, true), Err("BINARY"));
        assert_eq!(f.logged(), [r#""WAITING""#, r#""BINARY""#]);
    }
}
