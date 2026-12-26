use crate::{
    clock::{Clock, MAX_SKEW},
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
// Includes lock contention, time checks and any correction for a fast PC.
const MAX_RUN: Duration = Duration::from_secs(WAIT_LIMIT.as_secs() + MAX_SKEW as u64);
// Server owns a write/delete-denying CLI handle. Bridge only one adjacent
// slot, and only if this session opened and answered promptly.
const REUSE_LIMIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(250);
// Seconds between attempts after a transient failure. The last one repeats.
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
#[derive(Default, PartialEq)]
enum History {
    #[default]
    Scan,
    JustChecked,
}
fn allowed(j: &Job, tasks: &Tasks, live: bool, history: History) -> R<Value> {
    let p = load()?;
    check(!j.cancelled(), "CANCELLED")?;
    permitted(&p)?;
    check(
        Job::from(&p)?.is_some_and(|v| v.path == j.path && v.data == j.data),
        "JOB",
    )?;
    match history {
        History::Scan => inventory(tasks, Some(j))?,
        History::JustChecked => tasks.check_inventory(Some(&j.name), || Ok(()))?,
    }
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
// Only bounds waiting before the first reading. Never authorizes a send.
fn unverified_cutoff(t: i64) -> i64 {
    t - 15 + MAX_SKEW
}
fn remaining(cutoff: i64, at: i64) -> Duration {
    Duration::from_secs((cutoff - at).max(0) as u64)
}
fn timestamp(seconds: i64) -> Duration {
    Duration::from_secs(seconds as u64)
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
    type Request<'s>
    where
        Self::Session: 's;
    fn allowed(&mut self, j: &Job, live: bool, history: History) -> R<Value>;
    fn policy(&mut self) -> R<Value>;
    fn sample(&mut self) -> R<()>;
    fn current(&mut self) -> R<Duration>;
    fn wait(&mut self, until: Due, deadline: Duration, cancel: &dyn Fn() -> bool) -> R<()>;
    fn open(&mut self, pin: &Value) -> R<Self::Session>;
    fn check_pin(&mut self, s: &Self::Session, pin: &Value) -> R<()>;
    fn refresh_cli(&mut self, j: &mut Job, p: &Value) -> Result<(), Fault>;
    fn list(&mut self, s: &mut Self::Session, account: &str) -> R<Vec<Credit>>;
    fn prepare_consume<'s>(
        &mut self,
        s: &'s mut Self::Session,
        c: &Credit,
        target: &Value,
        key: Uuid,
    ) -> R<Self::Request<'s>>;
    fn write(&mut self, request: Self::Request<'_>, permit: File) -> R<()>;
    fn receive(&mut self, s: &mut Self::Session) -> R<Outcome>;
    fn disable(&mut self, j: &Job) -> R<()>;
    fn finish(&mut self, j: &mut Job, state: &str, reason: &str, sent: bool) -> R<()> {
        j.finish(state, reason, sent)
    }
    fn local(&self) -> i64 {
        now()
    }
    /// Monotonic time since launch, including the wait for both locks.
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time)
    }
}
struct Live<'a> {
    tasks: &'a Tasks,
    clock: Option<Clock>,
    start: Instant,
}
impl Io for Live<'_> {
    type Session = Server;
    type Request<'s> = server::PendingWrite<'s>;
    fn allowed(&mut self, j: &Job, live: bool, history: History) -> R<Value> {
        allowed(j, self.tasks, live, history)
    }
    fn policy(&mut self) -> R<Value> {
        load()
    }
    fn sample(&mut self) -> R<()> {
        self.clock = Some(Clock::sample()?);
        Ok(())
    }
    fn current(&mut self) -> R<Duration> {
        self.clock.as_ref().ok_or("TIME")?.precise()
    }
    fn wait(&mut self, until: Due, deadline: Duration, cancel: &dyn Fn() -> bool) -> R<()> {
        let result =
            self.clock
                .as_mut()
                .ok_or("TIME")?
                .wait(until.wall, self.start + until.elapsed, || {
                    cancel() || self.start.elapsed() >= deadline
                });
        if result == Err("CANCELLED") && self.start.elapsed() >= deadline && !cancel() {
            return Err("TIME");
        }
        result
    }
    fn open(&mut self, pin: &Value) -> R<Server> {
        server::open(pin)
    }
    fn check_pin(&mut self, s: &Server, pin: &Value) -> R<()> {
        check(s.checked_pin()? == pin, "CLI_CHANGED")
    }
    fn refresh_cli(&mut self, j: &mut Job, p: &Value) -> Result<(), Fault> {
        crate::controller::refresh_live(j, self.tasks, p)
    }
    fn list(&mut self, s: &mut Server, account: &str) -> R<Vec<Credit>> {
        Ok(s.list(Some(account))?.1)
    }
    fn prepare_consume<'s>(
        &mut self,
        s: &'s mut Server,
        c: &Credit,
        target: &Value,
        key: Uuid,
    ) -> R<Self::Request<'s>> {
        s.prepare_consume(c, target, key)
    }
    fn write(&mut self, request: Self::Request<'_>, permit: File) -> R<()> {
        request.write(permit)
    }
    fn receive(&mut self, s: &mut Server) -> R<Outcome> {
        s.receive_consume(12000)
    }
    fn disable(&mut self, j: &Job) -> R<()> {
        self.tasks.disable(&j.name)
    }
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}
/// Only the read-only steps named here can mark a failure as transient.
/// Every other error, including any identity mismatch, is final.
pub(crate) struct Fault {
    pub(crate) code: &'static str,
    transient: bool,
}
impl Fault {
    pub(crate) fn cli_read(code: &'static str) -> Self {
        Self {
            code,
            transient: matches!(code, "TIME" | "LOST" | "RPC" | "COMMAND" | "BUSY"),
        }
    }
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
/// What the requests of this run are known to have done.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sent {
    No,
    /// Every request was answered with an explicit nothingToReset.
    Nothing,
    /// A request may have used the credit. No later nothingToReset rules that out.
    Unknown,
}
/// Both lower bounds must be met, including after resampling or reconnecting.
#[derive(Clone, Copy)]
struct Due {
    wall: Duration,
    elapsed: Duration,
}
impl Due {
    fn start(t: i64) -> Self {
        Self {
            wall: timestamp(t - 300),
            elapsed: Duration::ZERO,
        }
    }
    fn ready(self, at: Duration, elapsed: Duration) -> bool {
        at >= self.wall && elapsed >= self.elapsed
    }
}
/// Survives a repeated attempt, so a retry can neither change the key nor add
/// or advance a request. It is never saved, so a restart cannot continue it.
struct Progress {
    history: History,
    deadline: Option<Duration>,
    key: Uuid,
    selected: Option<Credit>,
    sent: Sent,
    disarmed: bool,
    sends: u32,
    refreshed: bool,
    retries: i64,
    due: Option<Due>,
}
impl Progress {
    fn new() -> Self {
        Self {
            history: History::Scan,
            deadline: None,
            key: Uuid::new_v4(),
            selected: None,
            sent: Sent::No,
            disarmed: false,
            sends: 0,
            refreshed: false,
            retries: 0,
            due: None,
        }
    }
    // Later samples, retries and a CLI handover cannot restart this budget.
    fn anchor(&mut self, elapsed: Duration, cutoff: Duration, at: Duration) -> Duration {
        *self
            .deadline
            .get_or_insert_with(|| (elapsed + cutoff.saturating_sub(at)).min(MAX_RUN))
    }
}
// A lost response stays uncertain after the window closes.
fn closed(sent: Sent) -> R<End> {
    match sent {
        Sent::No => Ok(("NO_ACTION", "CUTOFF")),
        Sent::Nothing => Ok(("NO_ACTION", "NOTHING_TO_RESET")),
        Sent::Unknown => Err("LOST"),
    }
}
fn stopped(j: &Job) -> bool {
    j.cancelled() || marker().is_ok_and(|p| p.exists())
}
fn attempt(io: &mut impl Io, j: &mut Job, live: bool, run: &mut Progress) -> Result<End, Fault> {
    let p = io.allowed(j, live, std::mem::take(&mut run.history))?;
    // Only this process can know that it disarmed the job before a refused write.
    check(run.disarmed || j.armed(), "NOT_ARMED")?;
    let account = text(&p, "accountEmailSha256")?;
    let pin = &p["approvedCli"];
    let target = j.data["target"].clone();
    brief(io.sample(), CLOCK)?;
    let cutoff = timestamp(j.t - 15);
    let mut deadline = Duration::MAX;
    if live {
        let elapsed = io.elapsed();
        let at = brief(io.current(), CLOCK)?;
        deadline = run.anchor(elapsed, cutoff, at);
        if at >= cutoff {
            return Ok(closed(run.sent)?);
        }
        brief(io.wait(Due::start(j.t), deadline, &|| stopped(j)), CLOCK)?;
    }
    // Never carry a client across a failed check, replay or CLI handover.
    let mut spare = None;
    loop {
        let due = run.due.unwrap_or_else(|| Due::start(j.t));
        if live {
            let at = brief(io.current(), CLOCK)?;
            if at.max(due.wall) >= cutoff || due.elapsed >= deadline {
                return Ok(closed(run.sent)?);
            }
            let elapsed = io.elapsed();
            check(elapsed < deadline, "TIME")?;
            if !due.ready(at, elapsed) {
                let wake = (elapsed + due.wall.saturating_sub(at)).max(due.elapsed);
                if spare
                    .as_ref()
                    .is_some_and(|(_, limit, slot)| wake >= *limit || *slot != due.wall)
                {
                    spare = None;
                }
                let limit = spare
                    .as_ref()
                    .map_or(deadline, |(_, limit, _)| deadline.min(*limit));
                brief(io.wait(due, limit, &|| stopped(j)), CLOCK)?;
                continue;
            }
        }
        let opened = io.elapsed();
        let retained = spare
            .take()
            .filter(|(_, limit, slot)| opened < *limit && *slot == due.wall);
        let reuse_until = retained.as_ref().map(|(_, limit, _)| *limit);
        let mut client = if let Some((client, _, _)) = retained {
            check(io.allowed(j, live, History::Scan)? == p, "JOB")?;
            io.check_pin(&client, pin)?;
            client
        } else {
            match io.open(pin) {
                // An npm update can replace the file after the last sync.
                // One fully verified handover is allowed before the first send.
                Err("CLI_CHANGED") if live && !run.disarmed && !run.refreshed => {
                    io.refresh_cli(j, &p)?;
                    run.refreshed = true;
                    return attempt(io, j, live, run);
                }
                other => brief(other, CONNECT)?,
            }
        };
        brief(io.sample(), CLOCK)?;
        // Reuse is restricted both to the adjacent slot and to 20s from
        // opening. A slow read, save or controller lock can cross either.
        let needs_new_client = |at, elapsed| -> R<bool> {
            check(elapsed < deadline, "TIME")?;
            Ok(reuse_until
                .is_some_and(|limit| elapsed >= limit || at >= due.wall + Duration::from_secs(15)))
        };
        if live {
            let at = brief(io.current(), CLOCK)?;
            if at >= cutoff {
                return Ok(closed(run.sent)?);
            }
            if !due.ready(at, io.elapsed()) || needs_new_client(at, io.elapsed())? {
                continue;
            }
        }
        let final_rows = brief(io.list(&mut client, account), LIST)?;
        let policy = io.allowed(j, live, History::Scan)?;
        if reuse_until.is_some() {
            check(policy == p, "JOB")?;
        }
        if live {
            check(policy["approvedCli"] == *pin, "CLI_CHANGED")?;
            io.check_pin(&client, pin)?;
        }
        let at = brief(io.current(), CLOCK)?;
        check(
            !barrier(&mut policy.clone(), &final_rows, at.as_secs() as i64)?,
            "QUARANTINE",
        )?;
        let present = final_rows
            .iter()
            .any(|v| v.target["creditIdSha256"] == target["creditIdSha256"]);
        if run.sent == Sent::No && !present {
            return Err(REMOVED.into());
        }
        if run.retries == 0 || present {
            check(
                earliest(&final_rows)?.is_some_and(|v| v.target == target),
                "TARGET",
            )?;
        }
        if run.retries == 0 {
            run.selected = final_rows.into_iter().find(|v| v.target == target);
        }
        let credit = run.selected.as_ref().ok_or("TARGET")?;
        let at = brief(io.current(), CLOCK)?;
        if !live {
            check(at < cutoff, "CUTOFF")?;
            return Ok(("CHECKED", ""));
        }
        if at >= cutoff {
            return Ok(closed(run.sent)?);
        }
        if !due.ready(at, io.elapsed()) || needs_new_client(at, io.elapsed())? {
            continue;
        }
        // Durable before the request. A crash or power loss from here on reads as
        // indeterminate. Neither ID nor key can be reconstructed on restart.
        io.finish(j, "INDETERMINATE", DISPATCH_PENDING, true)?;
        run.disarmed = true;
        let latest = io.policy()?;
        check(!j.cancelled(), "CANCELLED")?;
        permitted(&latest)?;
        check(latest == policy, "JOB")?;
        let retried = if run.sent == Sent::No { &[] } else { CLOCK };
        let at = brief(io.current(), retried)?;
        if !window(j.t, at.as_secs() as i64) {
            return Ok(closed(run.sent)?);
        }
        if needs_new_client(at, io.elapsed())? {
            continue;
        }
        // Preparation may still fail or take us past cutoff. Only a known
        // disconnect here can restart the validation pass.
        let request = brief(
            io.prepare_consume(&mut client, credit, &target, run.key),
            &["LOST"],
        )?;
        // Pause and the final write must be ordered even if this process is
        // suspended between the earlier cancellation check and sending.
        let permit = crate::controller::begin_send(j, &latest)?;
        check(!marker()?.exists(), "MIGRATION")?;
        let sent_at = brief(io.current(), retried)?;
        let started = io.elapsed();
        if !window(j.t, sent_at.as_secs() as i64) {
            return Ok(closed(run.sent)?);
        }
        check(due.ready(sent_at, started), "TIME")?;
        if needs_new_client(sent_at, started)? {
            // Drop the permit and client. No request occurred, so the same
            // key and due time still apply after a fresh list and approval.
            continue;
        }
        run.sent = Sent::Unknown;
        run.sends += 1;
        let outcome = io
            .write(request, permit)
            .and_then(|()| io.receive(&mut client));
        let replied = io.elapsed();
        let replay = match classify(outcome, run.retries)? {
            Decision::Success => return Ok(("SUCCEEDED", "")),
            Decision::NextSlot => {
                run.sent = Sent::Nothing;
                if reuse_until.is_none() {
                    spare = Some((
                        client,
                        opened + REUSE_LIMIT,
                        timestamp(next(j.t, sent_at.as_secs() as i64)),
                    ));
                }
                None
            }
            Decision::Replay(delay) => {
                run.retries += 1;
                Some(Duration::from_secs(delay as u64))
            }
        };
        // Save both lower bounds *before* propagating an expired sample.
        // Projection is for scheduling only. A write always needs verified time.
        let reading = io.current();
        let response = reading
            .unwrap_or_else(|_| sent_at + (replied - started))
            .max(sent_at);
        let delay =
            replay.unwrap_or_else(|| timestamp(next(j.t, response.as_secs() as i64)) - response);
        run.due = Some(Due {
            wall: response + delay,
            elapsed: replied + delay,
        });
        brief(reading, CLOCK)?;
    }
}
/// Seconds until the next attempt. Close to the end the delays shrink, so that a
/// late recovery still leaves time for another attempt.
fn retry_delay(step: usize, left: u64) -> u64 {
    RETRY_DELAYS[step.min(RETRY_DELAYS.len() - 1)].min((left / 4).max(2))
}
/// Repeats a whole attempt after a transient failure of a read-only step, so every
/// check runs again. Requests follow only the replay rules inside the attempt.
fn dispatch(io: &mut impl Io, j: &mut Job, live: bool, run: &mut Progress) -> R<End> {
    let (mut step, mut sends) = (0, 0);
    // Bound even a frozen or rewound PC clock. This provisional limit is
    // used only to decide whether to try obtaining the first reading again.
    let unverified = (io.elapsed() + remaining(unverified_cutoff(j.t), io.local())).min(MAX_RUN);
    loop {
        let fault = match attempt(io, j, live, run) {
            Ok(end) => return Ok(end),
            Err(fault) => fault,
        };
        check(live && fault.transient, fault.code)?;
        if sends != run.sends {
            (step, sends) = (0, run.sends);
        }
        log("guard", "RETRY");
        let mut wake = None;
        loop {
            check(!j.cancelled(), "CANCELLED")?;
            check(!marker()?.exists(), "MIGRATION")?;
            let (limit, left) = if let Some(deadline) = run.deadline {
                // Never fall back to PC time after a verified sample expires.
                let left = io
                    .current()
                    .map_or(Duration::MAX, |at| timestamp(j.t - 15).saturating_sub(at));
                (deadline, left)
            } else {
                let local = io.local();
                // Keep short retries near the nominal cutoff. A fast PC can
                // reach it early, so allow the correction interval afterwards.
                if local < j.t - 15 {
                    (unverified.min(WAIT_LIMIT), remaining(j.t - 15, local))
                } else {
                    (unverified, remaining(unverified_cutoff(j.t), local))
                }
            };
            let elapsed = io.elapsed();
            let budget = limit.saturating_sub(elapsed).min(left);
            if budget.is_zero() {
                check(run.sent != Sent::No, fault.code)?;
                return closed(run.sent);
            }
            // A late wake (e.g. resume from sleep) counts toward the delay.
            let until = *wake.get_or_insert_with(|| {
                let left = budget.as_millis().div_ceil(1000) as u64;
                elapsed + Duration::from_secs(retry_delay(step, left))
            });
            if elapsed >= until {
                break;
            }
            io.sleep(POLL.min(budget).min(until - elapsed));
        }
        step += 1;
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
    let mut run = Progress::new();
    // Live admission just scanned all history under both locks. Consume the
    // exemption once, before any wait, retry, handover or final list check.
    run.history = History::JustChecked;
    let result = dispatch(io, j, true, &mut run);
    let end = match (result, run.sent) {
        (Ok(end), _) => end,
        (Err("CANCELLED"), Sent::No) if paused(j, io.policy()) => ("DISARMED", "PAUSED"),
        (Err(code), Sent::No) => ("FAILED", code),
        // This run used nothing. The reason says what ended the later checks.
        (Err(code), Sent::Nothing) => ("NO_ACTION", code),
        (Err(code), Sent::Unknown) => ("INDETERMINATE", code),
    };
    let saved = settle(io, j, end, run.sent != Sent::No);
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
                check(now() < unverified_cutoff(j.t), "CUTOFF")?;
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
            check(now() < unverified_cutoff(j.t), "CUTOFF")?;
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
        allowed(&locked.job, &tasks, true, History::Scan)?;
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
    let start = Instant::now();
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
        start,
    };
    if live {
        conclude(&mut io, &mut locked.job)
    } else {
        let mut run = Progress::new();
        dispatch(&mut io, &mut locked.job, false, &mut run).map(drop)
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
#[test]
fn retry_delays_are_capped_and_shrink_near_the_cutoff() {
    let delays: Vec<_> = (0..8).map(|step| retry_delay(step, 510)).collect();
    assert_eq!(delays, [2, 5, 10, 20, 30, 30, 30, 30]);
    for (left, delay) in [(120, 30), (100, 25), (40, 10), (12, 3), (8, 2), (1, 2)] {
        assert_eq!(retry_delay(9, left), delay);
    }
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
        pub(super) fn after(&self, change: impl FnOnce() + Send) -> R<Locked> {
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
        // Already past the nominal cutoff, but the PC could be fast.
        let f = Fixture::new(10);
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
            (17 - MAX_SKEW, LONG, "CUTOFF"),
            (15 - MAX_SKEW, LONG, "CUTOFF"),
            (10, HELD, "BUSY"),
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
        // A failure this early leaves the job armed for a later trigger.
        assert_eq!(read(&f.job.path).unwrap(), f.job.data);
    }
}
