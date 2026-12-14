use crate::common::*;
use std::time::{Duration, Instant};
fn measure(host: &str) -> R<(f64, f64)> {
    let path = env("SystemRoot")?.join(r"System32\w32tm.exe");
    for i in 0..3 {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(i));
        }
        let Ok(out) = output(
            hidden(&path).args([
                "/stripchart",
                &format!("/computer:{host}"),
                "/samples:1",
                "/rdtsc",
            ]),
            6,
        ) else {
            continue;
        };
        let buf = String::from_utf8_lossy(&out);
        if buf.to_ascii_lowercase().contains("0x800705b4") {
            continue;
        }
        let row = buf.lines().last().ok_or("TIME")?;
        let cols: Vec<_> = row.split(", ").map(str::trim).collect();
        check(
            cols.len() == 5 && cols[..3].iter().all(|s| s.parse::<u64>().is_ok()),
            "TIME",
        )?;
        let num = |s: &str| s.replace(',', ".").parse::<f64>().map_err(|_| "TIME");
        return Ok((num(cols[3])?, num(cols[4])?));
    }
    Err("TIME")
}
fn offset(a: (f64, f64), b: (f64, f64)) -> R<f64> {
    for (delay, skew) in [a, b] {
        check((0.0..=1.0).contains(&delay) && skew.abs() <= 180.0, "TIME")?;
    }
    check((a.1 - b.1).abs() <= 1.0, "TIME")?;
    Ok((a.1 + b.1) / 2.0)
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
        let data = output(
            hidden(&env("SystemRoot")?.join(r"System32\w32tm.exe")).args(["/query", "/status"]),
            6,
        )
        .unwrap_or_default();
        let s = String::from_utf8_lossy(&data).to_ascii_lowercase();
        let leap = s
            .lines()
            .find(|l| !l.trim().is_empty())
            .and_then(|l| l.split_once(':'))
            .and_then(|(_, v)| v.trim().chars().next());
        let sync = matches!(leap, Some('0' | '1' | '2'))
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
            let a = std::thread::spawn(|| measure("time.windows.com"));
            let b = measure("time.cloudflare.com");
            (offset(a.join().map_err(|_| "TIME")??, b?)?, "corrected")
        };
        let c = Self {
            offset,
            state,
            tick,
            base,
        };
        check(c.stable(), "TIME")?;
        Ok(c)
    }
    fn stable(&self) -> bool {
        (wall() - self.base - self.tick.elapsed().as_secs_f64()).abs() <= 1.0
    }
    pub fn current(&self) -> R<i64> {
        check(self.stable() && self.tick.elapsed().as_secs() < 60, "TIME")?;
        Ok((wall() + self.offset).floor() as i64)
    }
    pub fn wait(&mut self, until: i64, cancel: impl Fn() -> bool) -> R<()> {
        loop {
            if cancel() {
                return Err("CANCELLED");
            }
            if self.tick.elapsed().as_secs() >= 55 || !self.stable() {
                *self = Self::sample()?;
            }
            let left = until as f64 - wall() - self.offset;
            if left <= 0.0 {
                return Ok(());
            }
            let sleep = Duration::from_secs_f64(left.min(3.0));
            let before = Instant::now();
            std::thread::sleep(sleep);
            if before.elapsed() > sleep + Duration::from_secs(2) {
                *self = Self::sample()?;
            }
        }
    }
}
#[test]
fn bounds() {
    assert!(offset((1., 180.), (0., 179.)).is_ok());
    assert!(offset((0., -180.), (0., -180.)).is_ok());
    for a in [
        (0., 181.),
        (0., -181.),
        (1.1, 0.),
        (0., 1.1),
        (0., f64::NAN),
    ] {
        assert!(offset(a, (0., 0.)).is_err())
    }
}
