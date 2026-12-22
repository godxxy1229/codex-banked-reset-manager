//! The whole send path against a scripted connection and clock. The job files are
//! real files in a temporary root. Nothing here sends a request or sleeps.
use super::{
    contention::{Fixture, stored},
    *,
};
use serde_json::json;

type Hook = Box<dyn FnOnce(&mut Fake)>;
struct Fake {
    ms: i64,
    rows: Value,
    calls: Vec<String>,
    faults: Vec<(&'static str, &'static str)>,
    hooks: Vec<(&'static str, Hook)>,
    outcomes: Vec<R<Outcome>>,
    keys: Vec<Uuid>,
}
fn rows(id: &str, t: i64) -> Value {
    json!({"availableCount":1,"credits":[{"id":id,"expiresAt":t,"grantedAt":1,"status":"available","resetType":"codexRateLimits"}]})
}
impl Fake {
    /// Starts when the task does. A request beyond the given outcomes panics.
    fn new(f: &Fixture, outcomes: Vec<R<Outcome>>) -> Self {
        Self {
            ms: (f.job.t - 525) * 1000,
            rows: rows("fake", f.job.t),
            calls: vec![],
            faults: vec![],
            hooks: vec![],
            outcomes,
            keys: vec![],
        }
    }
    fn fail(mut self, step: &'static str, code: &'static str, times: usize) -> Self {
        self.faults.extend(vec![(step, code); times]);
        self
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
    type Session = ();
    fn allowed(&mut self, j: &Job, _: bool) -> R<Value> {
        self.step("allowed")?;
        check(!marker()?.exists(), "MIGRATION")?;
        let p = stored()?;
        check(!j.cancelled(), "CANCELLED")?;
        permitted(&p)?;
        check(Job::from(&p)?.is_some_and(|v| v.data == j.data), "JOB")?;
        Ok(p)
    }
    fn policy(&mut self) -> R<Value> {
        self.step("policy")?;
        stored()
    }
    fn sample(&mut self) -> R<()> {
        self.step("sample")
    }
    fn current(&mut self) -> R<i64> {
        self.step("current")?;
        Ok(self.local())
    }
    fn wait(&mut self, until: i64, cancel: &dyn Fn() -> bool) -> R<()> {
        self.step("wait")?;
        check(!cancel(), "CANCELLED")?;
        self.ms = self.ms.max(until * 1000);
        Ok(())
    }
    fn open(&mut self, _: &Value) -> R<()> {
        self.step("open")
    }
    fn list(&mut self, _: &mut (), _: &str) -> R<Vec<Credit>> {
        self.step("list")?;
        server::parse(&self.rows)
    }
    fn consume(&mut self, _: (), c: &Credit, target: &Value, key: Uuid) -> R<Outcome> {
        assert_eq!(c.target, *target);
        // The uncertain record must be on disk before any request.
        let saved = read(&Job::from(&stored().unwrap()).unwrap().unwrap().path).unwrap();
        assert_eq!(saved["execution"]["phase"], "postDispatch");
        self.keys.push(key);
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
        self.ms / 1000
    }
    fn sleep(&mut self, time: Duration) {
        let _ = self.step("sleep");
        self.ms += time.as_millis() as i64;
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
                "sample",
                "wait",
                "open",
                "sample",
                "list",
                "allowed",
                "INDETERMINATE",
                "policy",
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
fn retries_end_at_their_limit_and_at_the_cutoff() {
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![]).fail("sample", "TIME", 99);
    assert_eq!(conclude(&mut io, &mut job()), Err("TIME"));
    assert_eq!(io.count("sample"), RETRY_DELAYS.len() + 1);
    let waited = RETRY_DELAYS.iter().sum::<u64>() as i64;
    assert_eq!(io.local(), f.job.t - 525 + waited);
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
    // The failures that are transient before a send are final after it.
    for (step, code) in [
        ("wait", "TIME"),
        ("open", "LOST"),
        ("sample", "TIME"),
        ("list", "RPC"),
        ("INDETERMINATE", "WRITE"),
    ] {
        let f = Fixture::new(3600);
        let mut io =
            Fake::new(&f, vec![Err("LOST")]).on("consume", move |io| io.faults.push((step, code)));
        assert_eq!(conclude(&mut io, &mut job()), Err(code));
        assert_eq!((io.count("consume"), io.count("sleep")), (1, 0));
        recorded(&f, "INDETERMINATE", Some(code), "postDispatch");
        restart_never_sends(&f);
    }
    // A pause after a send cannot claim that nothing was sent.
    let f = Fixture::new(3600);
    let mut io = Fake::new(&f, vec![Err("LOST")]).on("consume", |_| job().cancel().unwrap());
    assert_eq!(conclude(&mut io, &mut job()), Err("CANCELLED"));
    recorded(&f, "INDETERMINATE", Some("CANCELLED"), "postDispatch");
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
