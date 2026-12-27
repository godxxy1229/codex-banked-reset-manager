//! The whole send path against a scripted connection and clock. The job files are
//! real files in a temporary root. Nothing here sends a request or sleeps.
use super::{
    contention::{Fixture, stored},
    *,
};
use serde_json::json;

mod corrections;
mod retries;
mod timing;
mod writing;

type Hook = Box<dyn FnOnce(&mut Fake)>;
struct Fake {
    ms: i64,
    local_skew: i64,
    replacement: Option<Value>,
    /// Monotonic time. It also advances while the clock is frozen.
    spent: u64,
    frozen: bool,
    /// One step fails with this code until the corrected time in milliseconds.
    outage: Option<(&'static str, &'static str, i64)>,
    rows: Value,
    calls: Vec<String>,
    faults: Vec<(&'static str, &'static str)>,
    hooks: Vec<(&'static str, Hook)>,
    outcomes: Vec<R<Outcome>>,
    prepared_key: Option<Uuid>,
    keys: Vec<Uuid>,
    /// Corrected time and session number of every request.
    times: Vec<i64>,
    sessions: Vec<usize>,
}
fn rows(id: &str, t: i64) -> Value {
    json!({"availableCount":1,"credits":[{"id":id,"expiresAt":t,"grantedAt":1,"status":"available","resetType":"codexRateLimits"}]})
}
impl Fake {
    /// Starts when the task does. A request beyond the given outcomes panics.
    fn new(f: &Fixture, outcomes: Vec<R<Outcome>>) -> Self {
        Self {
            ms: (f.job.t - 525) * 1000,
            local_skew: 0,
            replacement: None,
            spent: 0,
            frozen: false,
            outage: None,
            rows: rows("fake", f.job.t),
            calls: vec![],
            faults: vec![],
            hooks: vec![],
            outcomes,
            prepared_key: None,
            keys: vec![],
            times: vec![],
            sessions: vec![],
        }
    }
    fn fail(mut self, step: &'static str, code: &'static str, times: usize) -> Self {
        self.faults.extend(vec![(step, code); times]);
        self
    }
    fn until(mut self, step: &'static str, code: &'static str, end: i64) -> Self {
        self.outage = Some((step, code, end * 1000));
        self
    }
    fn pass(&mut self, ms: i64) {
        self.spent += ms as u64;
        if !self.frozen {
            self.ms += ms;
        }
    }
    // Force the next slot to exercise a fresh connection for open faults.
    fn after_response(&mut self, step: &'static str, code: &'static str) {
        if step == "open" {
            self.pass(REUSE_LIMIT.as_millis() as i64);
        }
        self.faults.push((step, code));
    }
    fn on(mut self, step: &'static str, hook: impl FnOnce(&mut Fake) + 'static) -> Self {
        self.hooks.push((step, Box::new(hook)));
        self
    }
    fn step(&mut self, name: &str) -> R<()> {
        self.calls.push(name.into());
        if let Some(i) = self.hooks.iter().position(|h| h.0 == name) {
            self.hooks.remove(i).1(self);
        }
        if let Some((_, code, _)) = self.outage.filter(|o| o.0 == name && self.ms < o.2) {
            return Err(code);
        }
        match self.faults.iter().position(|f| f.0 == name) {
            Some(i) => Err(self.faults.remove(i).1),
            None => Ok(()),
        }
    }
    fn count(&self, name: &str) -> usize {
        self.calls.iter().filter(|c| *c == name).count()
    }
}
impl Io for Fake {
    fn refresh_cli(&mut self, j: &mut Job, p: &Value) -> Result<(), Fault> {
        self.step("refresh_cli").map_err(Fault::cli_read)?;
        let pin = self.replacement.take().ok_or("CLI_CHANGED")?;
        crate::controller::test_commit_cli(&mut p.clone(), j, &pin, |v| {
            self.step("commit")?;
            store(v)
        })?;
        Ok(())
    }
    type Session = usize;
    type Request<'s> = (usize, Uuid);
    fn allowed(&mut self, j: &Job, _: bool, history: History) -> R<Value> {
        self.step("allowed")?;
        check(!marker()?.exists(), "MIGRATION")?;
        let p = stored()?;
        check(!j.cancelled(), "CANCELLED")?;
        permitted(&p)?;
        check(Job::from(&p)?.is_some_and(|v| v.data == j.data), "JOB")?;
        if history == History::Scan {
            self.step("history")?;
            inspect_other_jobs(Some(j), |_| {})?;
        }
        Ok(p)
    }
    fn policy(&mut self) -> R<Value> {
        self.step("policy")?;
        stored()
    }
    fn sample(&mut self) -> R<()> {
        self.step("sample")
    }
    fn current(&mut self) -> R<Duration> {
        self.step("current")?;
        Ok(Duration::from_millis(self.ms as u64))
    }
    fn wait(&mut self, until: Due, deadline: Duration, cancel: &dyn Fn() -> bool) -> R<()> {
        self.step("wait")?;
        check(!cancel(), "CANCELLED")?;
        let left = deadline.saturating_sub(self.elapsed()).as_millis() as i64;
        let delay = (until.wall.as_millis() as i64 - self.ms)
            .max(until.elapsed.saturating_sub(self.elapsed()).as_millis() as i64);
        self.pass(if self.frozen && delay > 0 {
            left
        } else {
            delay.min(left)
        });
        check(self.elapsed() < deadline, "TIME")
    }
    fn open(&mut self, _: &Value) -> R<usize> {
        self.step("open")?;
        Ok(self.count("open"))
    }
    fn check_pin(&mut self, _: &usize, pin: &Value) -> R<()> {
        self.step("check_pin")?;
        check(pin == &stored()?["approvedCli"], "CLI_CHANGED")
    }
    fn list(&mut self, _: &mut usize, account: &str) -> R<Vec<Credit>> {
        self.step("list")?;
        check(stored()?["accountEmailSha256"] == account, "ACCOUNT")?;
        server::parse(&self.rows)
    }
    fn prepare_consume<'s>(
        &mut self,
        session: &'s mut usize,
        c: &Credit,
        target: &Value,
        key: Uuid,
    ) -> R<Self::Request<'s>> {
        assert_eq!(c.target, *target);
        // Even an abandoned preparation belongs to the same request.
        assert_eq!(*self.prepared_key.get_or_insert(key), key);
        // The uncertain record must be on disk before any request.
        let saved = read(&Job::from(&stored().unwrap()).unwrap().unwrap().path).unwrap();
        assert_eq!(saved["execution"]["phase"], "postDispatch");
        assert_eq!(saved["execution"]["provisional"], true);
        self.step("before_write")?;
        Ok((*session, key))
    }
    fn write(&mut self, (session, key): Self::Request<'_>, permit: File) -> R<()> {
        self.keys.push(key);
        self.times.push(self.ms / 1000);
        self.sessions.push(session);
        assert_eq!(lock(&state("controller.lock")?).err(), Some("BUSY"));
        self.step("write")?;
        drop(permit);
        Ok(())
    }
    fn receive(&mut self, _: &mut usize) -> R<Outcome> {
        assert!(lock(&state("controller.lock")?).is_ok());
        self.step("consume")?;
        self.outcomes.remove(0)
    }
    fn disable(&mut self, _: &Job) -> R<()> {
        self.step("disable")
    }
    fn finish(&mut self, j: &mut Job, state: &str, reason: &str, sent: bool) -> R<()> {
        self.step(state)?;
        j.finish(state, reason, sent)
    }
    fn local(&self) -> i64 {
        self.ms / 1000 + self.local_skew
    }
    fn elapsed(&self) -> Duration {
        Duration::from_millis(self.spent)
    }
    fn sleep(&mut self, time: Duration) {
        let _ = self.step("sleep");
        self.pass(time.as_millis() as i64);
    }
}
fn job() -> Job {
    Job::from(&stored().unwrap()).unwrap().unwrap()
}
fn edit(f: &Fixture, change: impl FnOnce(&mut Value)) {
    let mut p = f.policy.clone();
    change(&mut p);
    save(&f.state("policy.json"), &p).unwrap();
}
fn recorded(f: &Fixture, state: &str, code: Option<&str>, phase: &str) {
    let data = read(&f.job.path).unwrap();
    assert_eq!(data["state"], state);
    assert_eq!(data["armed"], false);
    assert_eq!(data["execution"]["result"], state);
    assert_eq!(data["execution"]["failureCode"], json!(code));
    assert_eq!(data["execution"]["phase"], phase);
}
fn restart_never_sends(f: &Fixture) {
    let before = read(&f.job.path).unwrap();
    let refused = f.wait(Duration::ZERO).err();
    assert!(matches!(refused, Some("NOT_ARMED" | "CANCELLED")));
    let mut io = Fake::new(f, vec![]);
    assert_eq!(conclude(&mut io, &mut job()), Err("NOT_ARMED"));
    assert!(io.calls.is_empty());
    assert_eq!(read(&f.job.path).unwrap(), before);
}

#[test]
fn a_later_trigger_resumes_only_before_the_durable_dispatch_record() {
    for recorded_send in [false, true] {
        let f = Fixture::new(3600);
        // Simulate process loss by dropping both locks without running settle.
        // The two faults bracket the durable write and occur before any send.
        {
            let mut first = f.wait(Duration::ZERO).unwrap();
            let step = if recorded_send { "policy" } else { "list" };
            let mut io = Fake::new(&f, vec![]).fail(step, "READ", 1);
            let error = attempt(&mut io, &mut first.job, true, &mut Progress::new()).unwrap_err();
            assert_eq!(error.code, "READ");
            assert_eq!(io.count("consume"), 0);
        }
        if recorded_send {
            recorded(&f, "INDETERMINATE", Some("UNCONFIRMED"), "postDispatch");
        } else {
            let mut resumed = f.wait(Duration::ZERO).unwrap();
            let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]);
            io.pass(480_000); // Last scheduled start, 45 seconds before expiry.
            conclude(&mut io, &mut resumed.job).unwrap();
            assert_eq!(io.count("consume"), 1);
            recorded(&f, "SUCCEEDED", None, "postDispatch");
        }
        restart_never_sends(&f);
    }
}

#[test]
fn a_confirmed_success_is_saved_again_without_another_request() {
    for failures in 0..=SAVE_DELAYS.len() {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).fail("SUCCEEDED", "WRITE", failures);
        assert_eq!(conclude(&mut io, &mut job()), Ok(()));
        assert_eq!(io.count("SUCCEEDED"), failures + 1);
        // One uncertain record before the request, and none after the success.
        assert_eq!((io.count("consume"), io.count("INDETERMINATE")), (1, 1));
        recorded(&f, "SUCCEEDED", None, "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn an_unsaved_success_stays_uncertain_on_disk_and_is_logged() {
    let f = Fixture::new(3600);
    let tries = SAVE_DELAYS.len() + 1;
    let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).fail("SUCCEEDED", "WRITE", tries);
    assert_eq!(conclude(&mut io, &mut job()), Err("WRITE"));
    assert_eq!(io.count("SUCCEEDED"), tries);
    assert_eq!((io.count("consume"), io.count("INDETERMINATE")), (1, 1));
    assert_eq!(io.count("disable"), 1);
    recorded(&f, "INDETERMINATE", Some("UNCONFIRMED"), "postDispatch");
    assert_eq!(f.logged(), [r#""SUCCEEDED""#, r#""WRITE""#]);
    restart_never_sends(&f);
}

#[test]
fn saving_a_result_never_replaces_a_changed_manifest() {
    let f = Fixture::new(3600);
    let changed = json!({"state":"changed externally"});
    let path = f.job.path.clone();
    let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
        .fail("SUCCEEDED", "WRITE", 1)
        .on("sleep", move |_| {
            save(&path, &json!({"state":"changed externally"})).unwrap()
        });
    assert_eq!(conclude(&mut io, &mut job()), Err("JOB"));
    assert_eq!((io.count("consume"), io.count("SUCCEEDED")), (1, 1));
    assert_eq!(read(&f.job.path).unwrap(), changed);
}

#[test]
fn a_failed_record_before_the_send_means_no_send() {
    let tries = SAVE_DELAYS.len() + 1;
    for failures in [0, 1, tries] {
        let f = Fixture::new(3600);
        let mut j = job();
        let mut io = Fake::new(&f, vec![])
            .fail("INDETERMINATE", "WRITE", 1)
            .fail("FAILED", "WRITE", failures);
        assert_eq!(conclude(&mut io, &mut j), Err("WRITE"));
        assert_eq!((io.count("consume"), io.count("INDETERMINATE")), (0, 1));
        assert_eq!((io.count("open"), io.count("disable")), (1, 1));
        assert_eq!(f.logged()[0], r#""FAILED""#);
        if failures < tries {
            recorded(&f, "FAILED", Some("WRITE"), "preDispatch");
            restart_never_sends(&f);
        } else {
            // Nothing could be written, so memory and disk still say unsent.
            assert_eq!(read(&f.job.path).unwrap(), f.job.data);
            assert_eq!(j.data, f.job.data);
            assert_eq!(f.logged(), [r#""FAILED""#, r#""WRITE""#]);
        }
    }
}

#[test]
fn a_stop_between_the_record_and_the_send_is_recorded_as_unsent() {
    let cancel: fn(&mut Fake) = |_| job().cancel().unwrap();
    let clock: fn(&mut Fake) = |io| io.faults.push(("current", "TIME"));
    let late: fn(&mut Fake) = |io| io.ms += 285_000;
    let unreadable: fn(&mut Fake) = |io| io.faults.push(("policy", "READ"));
    for (hook, state, code) in [
        (cancel, "DISARMED", "PAUSED"),
        (clock, "FAILED", "TIME"),
        (late, "NO_ACTION", "CUTOFF"),
        (unreadable, "FAILED", "READ"),
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![]).on("policy", hook);
        let _ = conclude(&mut io, &mut job());
        assert_eq!((io.count("consume"), io.count("INDETERMINATE")), (0, 1));
        // This late, even a clock failure is final.
        assert_eq!((io.count("open"), io.count("sleep")), (1, 0));
        recorded(&f, state, Some(code), "preDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn a_transient_failure_before_the_first_send_repeats_every_check() {
    for (step, code) in [
        ("sample", "TIME"),
        ("wait", "TIME"),
        ("current", "TIME"),
        ("open", "LOST"),
        ("open", "COMMAND"),
        ("list", "LOST"),
        ("list", "RPC"),
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).fail(step, code, 1);
        assert_eq!(conclude(&mut io, &mut job()), Ok(()), "{step} {code}");
        assert_eq!((io.count("consume"), io.count("INDETERMINATE")), (1, 1));
        assert_eq!(f.logged(), [r#""RETRY""#, r#""SUCCEEDED""#]);
        // The attempt that sends ran the full sequence after the last delay.
        let last = io.calls.iter().rposition(|c| c == "sleep").unwrap();
        let sequence: Vec<_> = io.calls[last + 1..]
            .iter()
            .filter(|c| *c != "current")
            .collect();
        assert_eq!(
            sequence,
            [
                "allowed",
                "history",
                "sample",
                "wait",
                "open",
                "sample",
                "list",
                "allowed",
                "history",
                "check_pin",
                "INDETERMINATE",
                "policy",
                "before_write",
                "write",
                "consume",
                "SUCCEEDED",
                "disable"
            ]
        );
    }
}

#[test]
fn other_failures_are_never_retried() {
    for (step, code) in [
        ("allowed", "JOB"),
        ("allowed", "SCHEDULER"),
        ("sample", "PATH"),
        ("open", "CLI_CHANGED"),
        ("open", "SIGNATURE"),
        ("open", "PLATFORM"),
        ("open", "RPC"),
        ("check_pin", "CLI_CHANGED"),
        ("before_write", "PROTOCOL"),
        ("list", "ACCOUNT"),
        ("list", "LOGIN"),
        ("list", "PROTOCOL"),
        ("list", "LIST"),
        ("list", "CLI_CHANGED"),
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![]).fail(step, code, 1);
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!((io.count("consume"), io.count("sleep")), (0, 0));
        recorded(&f, "FAILED", Some(code), "preDispatch");
    }
}

#[test]
fn an_outage_of_three_minutes_still_sends_exactly_once() {
    // Time fails from the start of the task. The CLI is only opened in the window.
    for (step, code, start) in [
        ("sample", "TIME", 525),
        ("wait", "TIME", 525),
        ("open", "LOST", 300),
        ("list", "RPC", 300),
    ] {
        let f = Fixture::new(3600);
        let end = f.job.t - start + 180;
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).until(step, code, end);
        assert_eq!(conclude(&mut io, &mut job()), Ok(()), "{step}");
        assert_eq!((io.times.len(), io.count("INDETERMINATE")), (1, 1));
        let first = end.max(f.job.t - 300);
        assert!((first..=first + 30).contains(&io.times[0]), "{step}");
        recorded(&f, "SUCCEEDED", None, "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn a_recovery_is_used_until_the_cutoff_and_never_after_it() {
    for left in [285, 120, 60, 31, 30, 20, 10, 5] {
        let f = Fixture::new(3600);
        let cutoff = f.job.t - 15;
        let mut io =
            Fake::new(&f, vec![Ok(Outcome::Success)]).until("sample", "TIME", cutoff - left);
        assert_eq!(conclude(&mut io, &mut job()), Ok(()), "{left}");
        assert_eq!(io.times.len(), 1);
        assert!((cutoff - left..cutoff).contains(&io.times[0]), "{left}");
    }
    for (step, code) in [("sample", "TIME"), ("open", "COMMAND"), ("list", "LOST")] {
        for after in [0, 60] {
            let f = Fixture::new(3600);
            let cutoff = f.job.t - 15;
            // Once the clock is verified, even a sample outage ends at the
            // original cutoff. No allowance for a fast PC applies here.
            let mut io = Fake::new(&f, vec![]).on("wait", move |io| {
                io.outage = Some((step, code, (cutoff + after) * 1000));
            });
            assert_eq!(conclude(&mut io, &mut job()), Err(code));
            assert_eq!((io.count("consume"), io.count("INDETERMINATE")), (0, 0));
            assert_eq!(io.local(), cutoff);
            recorded(&f, "FAILED", Some(code), "preDispatch");
            restart_never_sends(&f);
        }
    }
}

#[test]
fn retries_end_with_a_frozen_clock_and_at_the_cutoff() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![]).until("sample", "TIME", i64::MAX / 1000);
    io.frozen = true;
    assert_eq!(conclude(&mut io, &mut job()), Err("TIME"));
    assert_eq!(io.local(), f.job.t - 525);
    assert!(io.elapsed() <= WAIT_LIMIT);
    assert!(io.elapsed() > WAIT_LIMIT - Duration::from_secs(2));
    assert!((15..=40).contains(&io.count("sample")));
    assert_eq!(io.count("consume"), 0);
    recorded(&f, "FAILED", Some("TIME"), "preDispatch");

    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![]).fail("list", "LOST", 99);
    io.ms = (f.job.t - 18) * 1000;
    assert_eq!(conclude(&mut io, &mut job()), Err("LOST"));
    // The first delay fits before the cutoff and the second does not.
    assert_eq!(io.count("list"), 2);
    assert_eq!(io.local(), f.job.t - 15);
    recorded(&f, "FAILED", Some("LOST"), "preDispatch");
}

#[test]
fn a_change_during_the_retry_delay_stops_the_send() {
    type Change = fn(&Fixture);
    let cancel: Change = |f| f.job.cancel().unwrap();
    let off: Change = |f| edit(f, |p| p["enabled"] = json!(false));
    let blocked: Change = |f| edit(f, |p| p["blocked"] = json!({"code":"ACCOUNT"}));
    let account: Change = |f| edit(f, |p| p["accountEmailSha256"] = json!("c".repeat(64)));
    let cli: Change = |f| edit(f, |p| p["approvedCli"] = json!({"codexVersion":"other"}));
    let migration: Change = |f| save(&f.state("migration.json"), &json!({})).unwrap();
    for (change, state, code) in [
        (cancel, "DISARMED", "PAUSED"),
        (off, "DISARMED", "PAUSED"),
        (blocked, "FAILED", "BLOCKED"),
        (account, "FAILED", "JOB"),
        (cli, "FAILED", "JOB_BINDING"),
        (migration, "FAILED", "MIGRATION"),
    ] {
        let f = std::rc::Rc::new(Fixture::new(3600));
        let g = f.clone();
        let mut io = Fake::new(&f, vec![])
            .fail("open", "LOST", 1)
            .on("sleep", move |_| change(&g));
        let mut j = job();
        assert!(conclude(&mut io, &mut j).is_err());
        assert_eq!((io.count("consume"), io.count("open")), (0, 1));
        if code == "PAUSED" && f.job.cancelled() || code == "MIGRATION" {
            // Seen at the next poll, without waiting out the delay.
            assert_eq!(io.count("sleep"), 1);
        }
        recorded(&f, state, Some(code), "preDispatch");
    }
    // A credit that changed or disappeared meanwhile is not sent either.
    for (id, shift, code) in [("fake", 60, "TARGET"), ("other", 0, REMOVED)] {
        let f = Fixture::new(3600);
        let t = f.job.t + shift;
        let mut io = Fake::new(&f, vec![])
            .fail("list", "RPC", 1)
            .on("sleep", move |io| io.rows = rows(id, t));
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!((io.count("consume"), io.count("list")), (0, 2));
        recorded(&f, "FAILED", Some(code), "preDispatch");
    }
}

#[test]
fn after_a_send_only_the_existing_replay_rules_apply() {
    // A lost response or an empty result repeats the request with the same key.
    for first in [Err("LOST"), Ok(Outcome::Empty)] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![first, Ok(Outcome::Success)]);
        assert_eq!(conclude(&mut io, &mut job()), Ok(()));
        assert_eq!((io.keys.len(), io.count("sleep")), (2, 0));
        assert_eq!(io.keys[0], io.keys[1]);
        recorded(&f, "SUCCEEDED", None, "postDispatch");
    }
    // A pause after a send cannot claim that nothing was sent.
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![Err("LOST")]).on("consume", |_| job().cancel().unwrap());
    assert_eq!(conclude(&mut io, &mut job()), Err("CANCELLED"));
    recorded(&f, "INDETERMINATE", Some("CANCELLED"), "postDispatch");
}

#[test]
fn consume_timeout_contract_controls_replays_after_dispatch() {
    let error = |payload: Value| {
        Err(server::rpc_error(
            "account/rateLimitResetCredit/consume",
            &payload,
        ))
    };
    let timeout = json!({"code":-32603,"message":"rate limit reset consume timed out"});
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![error(timeout.clone()), Ok(Outcome::Success)]);
    assert_eq!(conclude(&mut io, &mut job()), Ok(()));
    assert_eq!(io.sessions, [1, 2]);
    assert_eq!(io.keys[0], io.keys[1]);
    recorded(&f, "SUCCEEDED", None, "postDispatch");

    let mut extended = timeout.clone();
    extended["data"] = json!({"requestId":"future"});
    for prior_loss in [false, true] {
        let f = Fixture::new(3600);
        let mut replies = vec![error(extended.clone())];
        if prior_loss {
            replies.insert(0, error(timeout.clone()));
        }
        let count = replies.len();
        let mut io = Fake::new(&f, replies);
        assert_eq!(conclude(&mut io, &mut job()), Err("RPC"));
        assert_eq!(io.keys.len(), count);
        assert!(io.keys.iter().all(|key| *key == io.keys[0]));
        recorded(&f, "INDETERMINATE", Some("RPC"), "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn a_transient_failure_after_a_send_keeps_the_key_and_the_schedule() {
    for (first, earliest) in [(Err("LOST"), 2), (Ok(Outcome::Empty), 15)] {
        for (step, code) in [
            ("current", "TIME"),
            ("wait", "TIME"),
            ("sample", "TIME"),
            ("open", "LOST"),
            ("open", "COMMAND"),
            ("list", "LOST"),
            ("list", "RPC"),
        ] {
            let f = Fixture::new(3600);
            let answer = match &first {
                Err(code) => Err(*code),
                Ok(_) => Ok(Outcome::Empty),
            };
            let mut io = Fake::new(&f, vec![answer, Ok(Outcome::Success)])
                .on("consume", move |io| io.after_response(step, code));
            assert_eq!(conclude(&mut io, &mut job()), Ok(()), "{step} {code}");
            assert_eq!(f.logged(), [r#""RETRY""#, r#""SUCCEEDED""#]);
            assert_eq!(io.keys.len(), 2);
            assert_eq!(io.keys[0], io.keys[1]);
            // The retry never brings the second request forward.
            assert!(io.times[1] - io.times[0] >= earliest, "{step} {code}");
            recorded(&f, "SUCCEEDED", None, "postDispatch");
        }
    }
    // The clock is read again between the record and the request.
    let f = Fixture::new(3600);
    let mut io =
        Fake::new(&f, vec![Err("LOST"), Ok(Outcome::Success)]).on("consume", |io: &mut Fake| {
            let fail = |io: &mut Fake| io.faults.push(("current", "TIME"));
            io.hooks.push(("policy", Box::new(fail)));
        });
    assert_eq!(conclude(&mut io, &mut job()), Ok(()));
    assert_eq!((io.keys.len(), io.count("INDETERMINATE")), (2, 3));
    assert_eq!(io.keys[0], io.keys[1]);
}

#[test]
fn retries_never_add_a_request() {
    // Three lost responses are the limit, with or without failures in between.
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![Err("LOST"), Err("LOST"), Err("LOST")]);
    for _ in 0..3 {
        io = io.on("consume", |io| {
            io.faults.extend([("sample", "TIME"), ("list", "RPC")]);
        });
    }
    assert_eq!(conclude(&mut io, &mut job()), Err("LOST"));
    assert_eq!(io.keys.len(), 3);
    assert!(io.keys.iter().all(|key| *key == io.keys[0]));
    recorded(&f, "INDETERMINATE", Some("LOST"), "postDispatch");
    restart_never_sends(&f);
    // At most one request per slot while the answer stays nothingToReset.
    for failing in [false, true] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, (0..19).map(|_| Ok(Outcome::Empty)).collect());
        for _ in 0..if failing { 19 } else { 0 } {
            io = io.on("consume", |io| io.faults.push(("open", "LOST")));
        }
        assert_eq!(conclude(&mut io, &mut job()), Ok(()));
        let slots: Vec<_> = io.times.iter().map(|t| (t - f.job.t + 300) / 15).collect();
        assert!(slots.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(io.keys.iter().all(|key| *key == io.keys[0]));
        assert!(io.times.iter().all(|t| window(f.job.t, *t)));
        assert!(failing || slots.len() == 19);
        recorded(&f, "NO_ACTION", Some("NOTHING_TO_RESET"), "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn the_final_record_separates_no_use_from_a_lost_response() {
    let lost = || Err("LOST");
    let empty = || Ok(Outcome::Empty);
    type Case = (Vec<R<Outcome>>, R<()>, &'static str, &'static str);
    // Reading fails from the last answer until after the cutoff.
    let cases: [Case; 4] = [
        (vec![empty()], Ok(()), "NO_ACTION", "NOTHING_TO_RESET"),
        (
            vec![empty(), empty()],
            Ok(()),
            "NO_ACTION",
            "NOTHING_TO_RESET",
        ),
        (vec![lost()], Err("LOST"), "INDETERMINATE", "LOST"),
        (vec![empty(), lost()], Err("LOST"), "INDETERMINATE", "LOST"),
    ];
    for (answers, result, state, code) in cases {
        for (step, fault) in [("sample", "TIME"), ("open", "LOST"), ("list", "RPC")] {
            let f = Fixture::new(3600);
            let count = answers.len();
            let copy = answers.iter().map(|answer| match answer {
                Err(code) => Err(*code),
                Ok(_) => Ok(Outcome::Empty),
            });
            let end = f.job.t;
            let mut io = Fake::new(&f, copy.collect());
            for n in 1..=count {
                io = io.on("consume", move |io| {
                    if n == count {
                        if step == "open" {
                            io.pass(REUSE_LIMIT.as_millis() as i64);
                        }
                        io.outage = Some((step, fault, end * 1000));
                    }
                });
            }
            assert_eq!(conclude(&mut io, &mut job()), result, "{step}");
            assert_eq!(io.keys.len(), count);
            assert!(io.local() <= f.job.t - 15);
            recorded(&f, state, Some(code), "postDispatch");
            restart_never_sends(&f);
        }
    }
    // After a lost response nothingToReset may be the effect of that request.
    for answers in [vec![lost(), empty()], vec![empty(), lost(), empty()]] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, answers);
        assert_eq!(conclude(&mut io, &mut job()), Err("UNCONFIRMED"));
        recorded(&f, "INDETERMINATE", Some("UNCONFIRMED"), "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn a_permanent_failure_after_a_send_ends_the_run_with_its_reason() {
    for (answer, state) in [("LOST", "INDETERMINATE"), ("", "NO_ACTION")] {
        for (step, code) in [
            ("allowed", "JOB"),
            ("sample", "PATH"),
            ("open", "CLI_CHANGED"),
            ("open", "RPC"),
            ("list", "ACCOUNT"),
            ("list", "LOGIN"),
            ("list", "PROTOCOL"),
            ("INDETERMINATE", "WRITE"),
            ("policy", "READ"),
        ] {
            let f = Fixture::new(3600);
            let first = if answer.is_empty() {
                Ok(Outcome::Empty)
            } else {
                Err(answer)
            };
            let mut io =
                Fake::new(&f, vec![first]).on("consume", move |io| io.after_response(step, code));
            assert_eq!(conclude(&mut io, &mut job()), Err(code));
            assert_eq!((io.count("consume"), io.count("sleep")), (1, 0));
            recorded(&f, state, Some(code), "postDispatch");
            restart_never_sends(&f);
        }
        // A pause during a retry delay ends it at the next poll.
        let f = Fixture::new(3600);
        let first = if answer.is_empty() {
            Ok(Outcome::Empty)
        } else {
            Err(answer)
        };
        let mut io = Fake::new(&f, vec![first])
            .on("consume", |io| io.faults.push(("list", "LOST")))
            .on("sleep", |_| job().cancel().unwrap());
        assert_eq!(conclude(&mut io, &mut job()), Err("CANCELLED"));
        assert_eq!((io.count("consume"), io.count("sleep")), (1, 1));
        recorded(&f, state, Some("CANCELLED"), "postDispatch");
    }
    // An unclear answer to a later request outweighs the earlier nothingToReset.
    for code in ["RPC", "PROTOCOL", "OUTCOME", "CLI_CHANGED"] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Empty), Err(code)]);
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!(io.keys.len(), 2);
        recorded(&f, "INDETERMINATE", Some(code), "postDispatch");
        restart_never_sends(&f);
    }
}

#[test]
fn only_a_confirmed_pause_of_this_job_is_recorded_as_paused() {
    // A foreign or damaged cancel record still stops the send, as a failure.
    for record in [json!({"jobId":"other"}), Value::Null] {
        let f = Fixture::new(3600);
        save(&f.job.path.with_extension("json.cancel"), &record).unwrap();
        let mut io = Fake::new(&f, vec![]);
        assert_eq!(conclude(&mut io, &mut job()), Err("CANCELLED"));
        recorded(&f, "FAILED", Some("CANCELLED"), "preDispatch");
    }
}

#[test]
fn a_pause_seen_at_admission_is_finished_once_the_locks_are_free() {
    let f = Fixture::new(3600);
    let retire = || retire_paused(&f.job.path, &stored);
    assert_eq!(retire(), Err("NOT_ARMED"));
    f.job.cancel().unwrap();
    let held = lock(&f.state("dispatch.lock")).unwrap();
    assert_eq!(retire(), Err("BUSY"));
    assert_eq!(read(&f.job.path).unwrap(), f.job.data);
    drop(held);
    assert_eq!(retire(), Ok(()));
    recorded(&f, "DISARMED", Some("PAUSED"), "preDispatch");
    // A finished or uncertain record is never rewritten as a pause.
    for state in ["INDETERMINATE", "SUCCEEDED"] {
        let f = Fixture::new(3600);
        job().finish(state, "", true).unwrap();
        f.job.cancel().unwrap();
        let before = read(&f.job.path).unwrap();
        assert_eq!(retire_paused(&f.job.path, &stored), Err("NOT_ARMED"));
        assert_eq!(read(&f.job.path).unwrap(), before);
    }
}

#[test]
fn only_one_verified_cli_change_before_the_first_request() {
    for failure in [
        None,
        Some("ACCOUNT"),
        Some("SIGNATURE"),
        Some("WRITE"),
        Some("CANCELLED"),
        Some("CLI_CHANGED"),
    ] {
        let f = Fixture::new(3600);
        let mut io = Fake::new(&f, vec![Ok(Outcome::Success)]).fail("open", "CLI_CHANGED", 1);
        io.replacement = Some(json!({"codexVersion":"updated"}));
        if let Some(e) = failure {
            io = io.fail(
                if e == "CLI_CHANGED" {
                    "open"
                } else {
                    "refresh_cli"
                },
                e,
                1,
            );
        }
        let result = conclude(&mut io, &mut job());
        assert_eq!(result.err(), failure);
        assert_eq!(io.count("refresh_cli"), 1);
        assert_eq!(io.count("consume"), usize::from(failure.is_none()));
        if failure.is_none() {
            assert_eq!(stored().unwrap()["approvedCli"]["codexVersion"], "updated");
            assert_eq!(io.count("open"), 2);
        }
        restart_never_sends(&f);
    }
}

#[test]
fn changing_cli_after_a_request_never_changes_approval_or_sends_again() {
    for reply in [Ok(Outcome::Empty), Err("LOST")] {
        let f = Fixture::new(3600);
        let mut io =
            Fake::new(&f, vec![reply]).on("consume", |io| io.after_response("open", "CLI_CHANGED"));
        io.replacement = Some(json!({"codexVersion":"updated"}));
        assert_eq!(conclude(&mut io, &mut job()), Err("CLI_CHANGED"));
        assert_eq!((io.count("refresh_cli"), io.count("consume")), (0, 1));
        assert_eq!(stored().unwrap()["approvedCli"]["codexVersion"], "test");
        restart_never_sends(&f);
    }
}

#[test]
fn busy_reapproval_retries_without_retiring_the_job() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![Ok(Outcome::Success)])
        .fail("open", "CLI_CHANGED", 2)
        .fail("refresh_cli", "BUSY", 1);
    io.replacement = Some(json!({"codexVersion":"new"}));
    conclude(&mut io, &mut job()).unwrap();
    assert_eq!((io.count("refresh_cli"), io.count("consume")), (2, 1));
    assert!(io.count("sleep") > 0);
    restart_never_sends(&f);
}

#[test]
fn removed_during_handover_is_never_rearmed() {
    let f = Fixture::new(3600);
    let mut io =
        Fake::new(&f, vec![])
            .fail("open", "CLI_CHANGED", 1)
            .fail("refresh_cli", REMOVED, 1);
    assert_eq!(conclude(&mut io, &mut job()), Err(REMOVED));
    assert_eq!(io.count("consume"), 0);
    recorded(&f, "FAILED", Some(REMOVED), "preDispatch");
    restart_never_sends(&f);
}

#[test]
fn pause_between_last_clock_check_and_write_revokes_consent() {
    let f = Fixture::new(3600);
    let mut locked = f.wait(Duration::ZERO).unwrap();
    let mut io = Fake::new(&f, vec![]).on("policy", |io| {
        io.hooks.push((
            "current",
            Box::new(|_| {
                crate::controller::pause_tests::pause_running_job();
            }),
        ));
    });
    assert_eq!(conclude(&mut io, &mut locked.job), Err("CANCELLED"));
    assert_eq!(io.count("consume"), 0);
    recorded(&f, "DISARMED", Some("PAUSED"), "preDispatch");
}

#[test]
fn pause_after_the_write_allows_only_the_pending_answer() {
    for reply in [Ok(Outcome::Success), Ok(Outcome::Empty), Err("LOST")] {
        let f = Fixture::new(3600);
        let mut locked = f.wait(Duration::ZERO).unwrap();
        let mut io = Fake::new(&f, vec![reply]).on("consume", |_| {
            crate::controller::pause_tests::pause_running_job();
        });
        let _ = conclude(&mut io, &mut locked.job);
        assert_eq!(io.count("consume"), 1);
        assert_eq!(job().data["execution"]["phase"], "postDispatch");
        assert!(!job().armed());
    }
}
