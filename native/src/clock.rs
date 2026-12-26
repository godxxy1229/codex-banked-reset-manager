use crate::common::*;
use std::{
    path::Path,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(test)]
mod tests;

// Seconds before a w32tm process is stopped.
const LIMIT: u64 = 6;
// Largest accepted clock correction in seconds, in either direction.
pub(crate) const MAX_SKEW: i64 = 180;
// Different reasons one process may log. Repeats of a reason are never logged.
const REASONS: usize = 8;
static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn first(logged: &Mutex<Vec<String>>, reason: &str) -> bool {
    let Ok(mut logged) = logged.lock() else {
        return false;
    };
    let new = logged.len() < REASONS && !logged.iter().any(|r| r == reason);
    if new {
        logged.push(reason.into());
    }
    new
}
/// Logs why the clock was refused. Callers only ever see TIME.
/// Reasons are fixed codes, so no w32tm output or measured value reaches the log.
fn refuse(reason: &str) -> &'static str {
    // A check before installation must not create the log folder.
    if root().is_ok_and(|r| r.join("logs").is_dir()) && first(&LOGGED, reason) {
        log("clock", reason);
    }
    "TIME"
}
/// Delay and offset in seconds from a one-sample w32tm chart.
fn parse(buf: &str) -> R<(f64, f64)> {
    check(!buf.to_ascii_lowercase().contains("0x800705b4"), "NO_REPLY")?;
    let row = buf.lines().last().ok_or("PARSE")?;
    let cols: Vec<_> = row.split(", ").map(str::trim).collect();
    check(
        cols.len() == 5 && cols[..3].iter().all(|s| s.parse::<u64>().is_ok()),
        "PARSE",
    )?;
    let num = |s: &str| s.replace(',', ".").parse::<f64>().map_err(|_| "PARSE");
    Ok((num(cols[3])?, num(cols[4])?))
}
/// Fails with the reason of the last attempt, for the log only.
fn measure(path: &Path, host: &str) -> R<(f64, f64)> {
    let mut reason = "NO_REPLY";
    for i in 0..3 {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(i));
        }
        let start = Instant::now();
        let Ok(out) = output(
            hidden(path).args([
                "/stripchart",
                &format!("/computer:{host}"),
                "/samples:1",
                "/rdtsc",
            ]),
            LIMIT,
        ) else {
            reason = if start.elapsed() >= Duration::from_secs(LIMIT) {
                "TIMEOUT"
            } else {
                "COMMAND"
            };
            continue;
        };
        match parse(&String::from_utf8_lossy(&out)) {
            Err("NO_REPLY") => reason = "NO_REPLY",
            result => return result,
        }
    }
    Err(reason)
}
fn usable((delay, skew): (f64, f64)) -> R<f64> {
    check((0.0..=1.0).contains(&delay), "DELAY")?;
    check(skew.abs() <= MAX_SKEW as f64, "SKEW")?;
    Ok(skew)
}
/// Needs both sources, each usable and in agreement. The error names every failed source.
fn offset(windows: R<(f64, f64)>, cloudflare: R<(f64, f64)>) -> Result<f64, String> {
    match (windows.and_then(usable), cloudflare.and_then(usable)) {
        (Ok(a), Ok(b)) if (a - b).abs() <= 1.0 => Ok((a + b) / 2.0),
        (Ok(_), Ok(_)) => Err("DISAGREE".into()),
        (Err(a), Ok(_)) => Err(format!("WINDOWS_{a}")),
        (Ok(_), Err(b)) => Err(format!("CLOUDFLARE_{b}")),
        (Err(a), Err(b)) => Err(format!("WINDOWS_{a}+CLOUDFLARE_{b}")),
    }
}
fn wall() -> f64 {
    time::OffsetDateTime::now_utc().unix_timestamp_nanos() as f64 / 1e9
}
pub struct Clock {
    offset: f64,
    pub state: &'static str,
    tick: Instant,
    base: f64,
}
impl Clock {
    pub fn sample() -> R<Self> {
        let tick = Instant::now();
        let base = wall();
        let path = env("SystemRoot")?.join(r"System32\w32tm.exe");
        let data = output(hidden(&path).args(["/query", "/status"]), LIMIT).unwrap_or_default();
        let s = String::from_utf8_lossy(&data).to_ascii_lowercase();
        let leap = s
            .lines()
            .find(|l| !l.trim().is_empty())
            .and_then(|l| l.split_once(':'))
            .and_then(|(_, v)| v.trim().chars().next());
        let sync = matches!(leap, Some('0'..='2'))
            && s.lines().any(|l| {
                l.split_once(':').is_some_and(|(_, v)| {
                    let v = v.trim();
                    v == "time.windows.com"
                        || v.strip_prefix("time.windows.com,0x").is_some_and(|f| {
                            !f.is_empty() && f.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                })
            })
            && ![
                "unsynchronized",
                "not synchronized",
                "local cmos",
                "free-running system clock",
                "동기화되지 않음",
                "마지막으로 동기화한 시간: 지정되지 않음",
            ]
            .iter()
            .any(|x| s.contains(x));
        let (offset, state) = if sync {
            (0.0, "synchronized")
        } else {
            let other = path.clone();
            let a = std::thread::spawn(move || measure(&other, "time.windows.com"));
            let b = measure(&path, "time.cloudflare.com");
            let a = a.join().unwrap_or(Err("THREAD"));
            (offset(a, b).map_err(|r| refuse(&r))?, "corrected")
        };
        let c = Self {
            offset,
            state,
            tick,
            base,
        };
        if !c.stable(wall(), c.tick.elapsed()) {
            return Err(refuse("WALL_JUMP"));
        }
        Ok(c)
    }
    fn stable(&self, now: f64, age: Duration) -> bool {
        (now - self.base - age.as_secs_f64()).abs() <= 1.0
    }
    pub fn current(&self) -> R<i64> {
        Ok(self.precise()?.as_secs() as i64)
    }
    /// Keep the fraction of the verified wall reading for dispatch budgets.
    pub(crate) fn precise(&self) -> R<Duration> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "TIME")?;
        self.corrected(now, self.tick.elapsed())
    }
    fn corrected(&self, now: Duration, age: Duration) -> R<Duration> {
        if !self.stable(now.as_secs_f64(), age) {
            return Err(refuse("WALL_JUMP"));
        }
        // An old sample is routine and only needs a new one, so it is not logged.
        check(age.as_secs() < 60, "TIME")?;
        let correction = Duration::try_from_secs_f64(self.offset.abs()).map_err(|_| "TIME")?;
        if self.offset < 0.0 {
            now.checked_sub(correction)
        } else {
            now.checked_add(correction)
        }
        .ok_or("TIME")
    }
    pub fn wait(
        &mut self,
        until: Duration,
        not_before: Instant,
        cancel: impl Fn() -> bool,
    ) -> R<()> {
        let mut resumed = false;
        loop {
            if cancel() {
                return Err("CANCELLED");
            }
            if resumed
                || self.tick.elapsed().as_secs() >= 55
                || !self.stable(wall(), self.tick.elapsed())
            {
                *self = Self::sample()?;
                if cancel() {
                    return Err("CANCELLED");
                }
            }
            let left = until
                .saturating_sub(self.precise()?)
                .max(not_before.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Ok(());
            }
            let sleep = left.min(Duration::from_millis(250));
            let before = Instant::now();
            std::thread::sleep(sleep);
            resumed = before.elapsed() > sleep + Duration::from_secs(2);
        }
    }
}
#[test]
fn bounds() {
    assert!(offset(Ok((1., 180.)), Ok((0., 179.))).is_ok());
    assert!(offset(Ok((0., -180.)), Ok((0., -180.))).is_ok());
    for a in [
        (0., 181.),
        (0., -181.),
        (1.1, 0.),
        (0., 1.1),
        (0., f64::NAN),
    ] {
        assert!(offset(Ok(a), Ok((0., 0.))).is_err())
    }
}
