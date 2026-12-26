use crate::{common::*, trust};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, sync_channel},
    time::{Duration, Instant},
};
use uuid::Uuid;

const CONSUME_METHOD: &str = "account/rateLimitResetCredit/consume";
const CONSUME_TIMEOUT: (i64, &str) = (-32603, "rate limit reset consume timed out");

pub struct Server {
    child: Child,
    verified: Option<trust::Verified>,
    rx: Receiver<R<Value>>,
    id: u64,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
pub struct Credit {
    id: String,
    pub target: Value,
}
impl Credit {
    pub fn expiry(&self) -> Option<i64> {
        self.target["expiresAt"].as_i64()
    }
}
pub(crate) fn parse(summary: &Value) -> R<Vec<Credit>> {
    let rows = summary["credits"].as_array().ok_or("LIST")?;
    check(
        summary.as_object().is_some_and(|fields| fields.len() == 2)
            && summary["availableCount"].as_u64() == Some(rows.len() as u64),
        "LIST",
    )?;
    let mut out: Vec<Credit> = Vec::new();
    for row in rows {
        let id = text(row, "id").map_err(|_| "LIST")?;
        check(
            row.as_object().is_some_and(|o| {
                o.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "id" | "expiresAt"
                            | "grantedAt"
                            | "status"
                            | "resetType"
                            | "title"
                            | "description"
                    )
                })
            }) && id.trim() == id
                && !out.iter().any(|c| c.id == id)
                && row["status"] == "available"
                && row["resetType"] == "codexRateLimits",
            "LIST",
        )?;
        let granted = row["grantedAt"]
            .as_i64()
            .filter(|&n| n > 0 && n < 253402300800)
            .ok_or("LIST")?;
        let expires = row.get("expiresAt").ok_or("LIST")?;
        check(
            expires.is_null()
                || expires
                    .as_i64()
                    .is_some_and(|n| n > granted && n < 253402300800),
            "LIST",
        )?;
        for k in ["title", "description"] {
            check(row[k].is_null() || row[k].is_string(), "LIST")?
        }
        out.push(Credit{id:id.into(),target:json!({"creditIdSha256":digest(id.as_bytes()),"expiresAt":expires,"grantedAt":granted,"resetType":"codexRateLimits"})});
    }
    out.sort_by_key(|c| c.expiry().unwrap_or(i64::MAX));
    Ok(out)
}
pub fn earliest(rows: &[Credit]) -> R<Option<&Credit>> {
    let Some(first) = rows.first().filter(|c| c.expiry().is_some()) else {
        return Ok(None);
    };
    check(
        !rows.get(1).is_some_and(|c| c.expiry() == first.expiry()),
        "TIE",
    )?;
    Ok(Some(first))
}
pub fn open(pin: &Value) -> R<Server> {
    connect(trust::pinned(pin)?)
}
fn connect(verified: trust::Verified) -> R<Server> {
    let pin = &verified.pin;
    let mut server = Server::start(
        hidden(Path::new(text(pin, "codexExe")?)).args(["app-server", "--stdio"]),
        Path::new(text(pin, "codexHome")?),
    )?;
    verified.unchanged()?;
    server.verified = Some(verified);
    Ok(server)
}
pub fn probe(expected: Option<&str>, policy: &Value) -> R<(Server, String, Vec<Credit>)> {
    let home = if std::env::var_os("CODEX_HOME").is_some() {
        env("CODEX_HOME")?
    } else {
        env("USERPROFILE")?.join(".codex")
    };
    let mut server = connect(trust::verify(&home, policy)?)?;
    let (account, rows) = server.list(expected)?;
    Ok((server, account, rows))
}
#[derive(PartialEq, Debug)]
pub enum Outcome {
    Success,
    Empty,
    Denied,
}
impl Outcome {
    // The schema check and the live decoder share the exact wire contract.
    pub(crate) const VALUES: [(&str, Self); 4] = [
        ("alreadyRedeemed", Self::Success),
        ("noCredit", Self::Denied),
        ("nothingToReset", Self::Empty),
        ("reset", Self::Success),
    ];

    pub(crate) fn field(object: &Value) -> Option<&Value> {
        let fields = object.as_object()?;
        if fields.len() != 1 {
            return None;
        }
        fields.get("outcome")
    }

    fn parse(result: &Value) -> R<Self> {
        let name = Self::field(result)
            .and_then(Value::as_str)
            .ok_or("OUTCOME")?;
        Self::VALUES
            .into_iter()
            .find_map(|(wire, outcome)| (wire == name).then_some(outcome))
            .ok_or("OUTCOME")
    }
}
// Only the two-field error contract can authorize another request.
fn exact_error(e: &Value) -> Option<(i64, &str)> {
    if e.as_object()?.len() != 2 {
        return None;
    }
    Some((e["code"].as_i64()?, e["message"].as_str()?))
}

pub(crate) fn rpc_error(method: &str, e: &Value) -> &'static str {
    match method {
        "account/read" | "account/rateLimits/read" => read_error(e),
        CONSUME_METHOD if exact_error(e) == Some(CONSUME_TIMEOUT) => "LOST",
        _ => "RPC",
    }
}

// Only retry upstream/internal errors and overload during read-only calls.
// An authentication rejection can itself arrive as an internal error.
fn read_error(e: &Value) -> &'static str {
    let Some((code, message)) = exact_error(e) else {
        return "PROTOCOL";
    };
    let message = message.to_ascii_lowercase();
    if matches!(code, 401 | 403)
        || [
            "401",
            "403",
            "unauthoriz",
            "unauthoris",
            "forbidden",
            "authenticat",
            "log in",
            "login",
            "logged in",
            "sign in",
            "token",
        ]
        .iter()
        .any(|s| message.contains(s))
    {
        "LOGIN"
    } else if matches!(code, -32603 | -32001) {
        "RPC"
    } else {
        "RPC_REJECTED"
    }
}

#[test]
fn retry_only_transient_read_errors() {
    for (code, message, expected) in [
        (-32603, "upstream error", "RPC"),
        (-32001, "busy", "RPC"),
        (-32603, "HTTP 401 Unauthorized", "LOGIN"),
        (-32603, "refresh token expired", "LOGIN"),
        (403, "access denied", "LOGIN"),
        (-32601, "unknown method", "RPC_REJECTED"),
    ] {
        assert_eq!(
            read_error(&json!({"code":code, "message":message})),
            expected
        );
    }
    assert_eq!(read_error(&json!({"code":-32603})), "PROTOCOL");
    assert_eq!(
        read_error(&json!({"code":-32603,"message":"upstream error","data":{}})),
        "PROTOCOL"
    );
}
/// An encoded request bound to this child's already-open pipe. Once handed
/// off, even an error from the first write is a possible dispatch.
pub(crate) struct PendingWrite<'a> {
    input: &'a mut std::process::ChildStdin,
    line: String,
}
impl PendingWrite<'_> {
    pub(crate) fn write(self, _permit: File) -> R<()> {
        write_line(self.input, self.line.as_bytes())
    }
}
fn write_line(input: &mut impl Write, line: &[u8]) -> R<()> {
    input.write_all(line).map_err(|_| "LOST")
}
fn notification(r: &Value) -> bool {
    r.get("id").is_none()
        && r["method"].is_string()
        && r.get("result").is_none()
        && r.get("error").is_none()
}
impl Server {
    pub fn checked_pin(&self) -> R<&Value> {
        self.verified.as_ref().ok_or("CLI")?.checked_pin()
    }

    // A session lasts one controller operation. Never reuse the first
    // account or limits response when deciding whether to arm a new job.
    pub fn confirm(&mut self, account: &str, target: &Value) -> R<Vec<Credit>> {
        let (_, rows) = self.list(Some(account))?;
        check(
            earliest(&rows)?.is_some_and(|v| v.target == *target),
            "TARGET",
        )?;
        Ok(rows)
    }
    fn start(cmd: &mut Command, home: &Path) -> R<Self> {
        let mut child = cmd
            .env("CODEX_HOME", home)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|_| "CLI")?;
        let pipe = child.stdout.take().ok_or("CLI")?;
        let (tx, rx) = sync_channel(8);
        std::thread::spawn(move || {
            let mut buf = BufReader::new(pipe);
            loop {
                let mut line = Vec::new();
                if buf
                    .by_ref()
                    .take(2_000_000)
                    .read_until(b'\n', &mut line)
                    .unwrap_or(0)
                    == 0
                {
                    break;
                }
                if tx
                    .send(serde_json::from_slice(&line).map_err(|_| "PROTOCOL"))
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut s = Self {
            child,
            rx,
            id: 0,
            verified: None,
        };
        let r=s.rpc("initialize",json!({"clientInfo":{"name":"codex-reset-credit-guard","title":"Codex Usage Limit Reset Guard","version":env!("CARGO_PKG_VERSION")}}),15000)?;
        check(
            r["platformFamily"] == "windows"
                && r["platformOs"] == "windows"
                && Path::new(text(&r, "codexHome")?) == home,
            "PLATFORM",
        )?;
        s.write(Self::line(json!({"method":"initialized"})))?;
        Ok(s)
    }
    fn line(v: Value) -> String {
        let mut line = v.to_string();
        line.push('\n');
        line
    }
    fn write(&mut self, line: String) -> R<()> {
        write_line(self.child.stdin.as_mut().ok_or("LOST")?, line.as_bytes())
    }
    fn rpc(&mut self, method: &str, params: Value, ms: u64) -> R<Value> {
        let line = self.request(method, params);
        self.write(line)?;
        self.receive(method, ms)
    }
    fn request(&mut self, method: &str, params: Value) -> String {
        self.id += 1;
        let mut msg = json!({"method":method,"id":self.id});
        if !params.is_null() {
            msg["params"] = params;
        }
        Self::line(msg)
    }
    fn receive(&mut self, method: &str, ms: u64) -> R<Value> {
        let start = Instant::now();
        for _ in 0..128 {
            let limit = Duration::from_millis(ms)
                .checked_sub(start.elapsed())
                .ok_or("LOST")?;
            let r = self.rx.recv_timeout(limit).map_err(|_| "LOST")??;
            if notification(&r) {
                continue;
            }
            check(
                r["id"].as_u64() == Some(self.id) && r.as_object().is_some_and(|o| o.len() == 2),
                "PROTOCOL",
            )?;
            if let Some(e) = r.get("error") {
                return Err(rpc_error(method, e));
            }
            return r.get("result").cloned().ok_or("PROTOCOL");
        }
        Err("PROTOCOL")
    }
    pub fn list(&mut self, expected: Option<&str>) -> R<(String, Vec<Credit>)> {
        let a = self.rpc("account/read", json!({"refreshToken":false}), 15000)?;
        check(a["account"]["type"] == "chatgpt", "LOGIN")?;
        let email = text(&a["account"], "email")?.trim().to_lowercase();
        let account = digest(email.as_bytes());
        check(expected.is_none_or(|x| x == account), "ACCOUNT")?;
        let l = self.rpc("account/rateLimits/read", Value::Null, 15000)?;
        if let Some(verified) = &self.verified {
            verified.unchanged()?;
        }
        Ok((account, parse(&l["rateLimitResetCredits"])?))
    }
    // The child may still be running after closing stdout. No RPC is pending
    // here, so only notifications are legitimate before the next request.
    fn check_connection(&mut self) -> R<()> {
        use std::sync::mpsc::TryRecvError;
        check(self.child.try_wait().map_err(|_| "CLI")?.is_none(), "LOST")?;
        for _ in 0..128 {
            match self.rx.try_recv() {
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => return Err("LOST"),
                Ok(message) => check(notification(&message?), "PROTOCOL")?,
            }
        }
        Err("PROTOCOL")
    }
    // No public method accepts an arbitrary ID, nor can callers omit it.
    pub(crate) fn prepare_consume(
        &mut self,
        c: &Credit,
        expected: &Value,
        key: Uuid,
    ) -> R<PendingWrite<'_>> {
        check(
            c.target == *expected
                && !c.id.trim().is_empty()
                && digest(c.id.as_bytes()) == expected["creditIdSha256"]
                && key.get_version_num() == 4,
            "TARGET",
        )?;
        let line = self.request(
            CONSUME_METHOD,
            json!({"creditId":c.id,"idempotencyKey":key.to_string()}),
        );
        if let Some(verified) = &self.verified {
            verified.unchanged()?;
        }
        self.check_connection()?;
        let input = self.child.stdin.as_mut().ok_or("LOST")?;
        Ok(PendingWrite { input, line })
    }
    pub(crate) fn receive_consume(&mut self, timeout: u64) -> R<Outcome> {
        let r = self.receive(CONSUME_METHOD, timeout)?;
        Outcome::parse(&r)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fake(args: &[(&str, &str)]) -> Server {
        let mut cmd = if let Some(python) = std::env::var_os("CODEX_RESET_TEST_PYTHON") {
            hidden(Path::new(&python))
        } else {
            let mut launcher = hidden(Path::new("py.exe"));
            launcher.arg("-3.13");
            launcher
        };
        cmd.args(["-B", "../tests/fake_app_server.py"])
            .env("FAKE_EXPECTED_CREDIT_ID", "fake-credit-id")
            .env("FAKE_REQUIRE_STABLE_REPLAY", "1")
            .env("FAKE_INTERLEAVE_NOTIFICATION", "1");
        for &(k, v) in args {
            cmd.env(k, v);
        }
        Server::start(&mut cmd, Path::new(r"C:\fake-codex-home")).unwrap()
    }
    #[test]
    fn only_exact_consume_timeout_can_be_replayed() {
        let mut s = fake(&[]);
        let (tx, rx) = std::sync::mpsc::channel();
        s.rx = rx;
        let id = s.id;
        let method = "account/rateLimitResetCredit/consume";
        let timeout = "rate limit reset consume timed out";
        let error = json!({"code":-32603,"message":timeout});
        let mut receive = |method, reply| {
            tx.send(Ok(reply)).unwrap();
            s.receive(method, 500)
        };
        assert_eq!(receive(method, json!({"id":id,"error":error})), Err("LOST"));
        assert_eq!(
            receive("initialize", json!({"id":id,"error":error})),
            Err("RPC")
        );
        for other in [
            json!({"code":-32603,"message":timeout,"data":{"requestId":"future"}}),
            json!({"code":-32603,"message":timeout,"data":null}),
            json!({"code":-32603.0,"message":timeout}),
            json!({"code":-32602,"message":timeout}),
            json!({"code":-32603,"message":format!("{timeout} ")}),
            json!([]),
            Value::Null,
        ] {
            assert_eq!(receive(method, json!({"id":id,"error":other})), Err("RPC"));
        }
        for invalid in [
            json!({"id":id,"error":error,"result":null}),
            json!({"id":id,"error":error,"requestId":"future"}),
            json!({"id":id,"result":{"outcome":"reset"},"requestId":"future"}),
            json!({"id":id+1,"error":error}),
        ] {
            assert_eq!(receive(method, invalid), Err("PROTOCOL"));
        }
    }
    #[test]
    fn consume_requires_one_known_outcome() {
        for (name, expected) in [
            ("reset", Outcome::Success),
            ("alreadyRedeemed", Outcome::Success),
            ("nothingToReset", Outcome::Empty),
            ("noCredit", Outcome::Denied),
        ] {
            assert_eq!(Outcome::parse(&json!({"outcome":name})), Ok(expected));
            let extra = json!({"outcome":name, "requestId":"future"});
            assert_eq!(Outcome::parse(&extra), Err("OUTCOME"));
        }
        for invalid in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"requestId":"reset"}),
            json!({"outcome":null}),
            json!({"outcome":["reset"]}),
            json!({"outcome":{"name":"reset"}}),
            json!({"outcome":"future"}),
        ] {
            assert_eq!(Outcome::parse(&invalid), Err("OUTCOME"));
        }
    }
    #[test]
    fn transport() {
        let mut s = fake(&[
            (
                "FAKE_CONSUME_OUTCOMES",
                r#"["nothingToReset","alreadyRedeemed","reset","noCredit","new"]"#,
            ),
            ("FAKE_DROP_CONSUME_RESPONSES", "1"),
        ]);
        let (a, v) = s.list(None).unwrap();
        assert_eq!(s.list(Some("wrong")).err(), Some("ACCOUNT"));
        assert!(s.list(Some(&a)).is_ok());
        let c = &v[0];
        let k = Uuid::new_v4();
        assert_eq!(s.prepare_consume(c, &Value::Null, k).err(), Some("TARGET"));
        // Refusing final approval after serialization must not reach the pipe.
        drop(s.prepare_consume(c, &c.target, k).unwrap());
        let send = |s: &mut Server| {
            s.prepare_consume(c, &c.target, k)?
                .write(tempfile::tempfile().unwrap())?;
            s.receive_consume(300)
        };
        for result in [
            Err("LOST"),
            Ok(Outcome::Empty),
            Ok(Outcome::Success),
            Ok(Outcome::Success),
            Ok(Outcome::Denied),
            Err("OUTCOME"),
        ] {
            assert_eq!(send(&mut s), result);
        }
        let mut s = fake(&[("FAKE_EOF_ON_CONSUME", "1")]);
        assert_eq!(send(&mut s), Err("LOST"));
        s.child.wait().unwrap();
        assert_eq!(s.prepare_consume(c, &c.target, k).err(), Some("LOST"));
        let mut s = fake(&[]);
        drop(s.child.stdin.take());
        assert_eq!(s.prepare_consume(c, &c.target, k).err(), Some("LOST"));
    }
    #[test]
    fn closed_reply_pipe_or_stale_reply_refuses_the_first_write() {
        let mut s = fake(&[]);
        let (_, rows) = s.list(None).unwrap();
        let c = &rows[0];
        for stale in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            s.rx = rx;
            tx.send(Ok(json!({"method":"notification"}))).unwrap();
            if stale {
                tx.send(Ok(json!({"id":s.id,"result":{}}))).unwrap();
            }
            drop(tx);
            assert_eq!(
                s.prepare_consume(c, &c.target, Uuid::new_v4()).err(),
                Some(if stale { "PROTOCOL" } else { "LOST" })
            );
        }
    }
    #[test]
    fn a_failed_write_including_a_partial_line_is_lost() {
        for capacity in [0, 1, 4] {
            let mut bytes = [0; 4];
            let mut output = &mut bytes[..capacity];
            assert_eq!(write_line(&mut output, b"test\n"), Err("LOST"));
            assert_eq!(&bytes[..capacity], &b"test"[..capacity]);
        }
    }
    #[test]
    fn enrollment_rereads_both_endpoints() {
        let mut session = fake(&[]);
        let (account, rows) = session.list(None).unwrap();
        let target = &rows[0].target;
        let start = session.id;
        session.confirm(&account, target).unwrap();
        assert_eq!(session.id, start + 2);
        assert_eq!(session.confirm("different", target).err(), Some("ACCOUNT"));
        assert_eq!(session.id, start + 3);
        let replies = r#"[{"rateLimitResetCredits":{"availableCount":1,"credits":[{"id":"fake","status":"available","resetType":"codexRateLimits","grantedAt":1,"expiresAt":99}]}},{"rateLimitResetCredits":{"availableCount":0,"credits":[]}}]"#;
        let mut session = fake(&[("FAKE_RATE_LIMITS_RESPONSES", replies)]);
        let (account, rows) = session.list(None).unwrap();
        assert_eq!(
            session.confirm(&account, &rows[0].target).err(),
            Some("TARGET")
        );
        let mut session = fake(&[]);
        drop(session.child.stdin.take());
        session.child.wait().unwrap();
        assert_eq!(session.confirm(&account, target).err(), Some("LOST"));
    }
    #[test]
    fn lists() {
        let x = json!({"id":"a","expiresAt":101,"grantedAt":2,"status":"available","resetType":"codexRateLimits"});
        let mut y = x.clone();
        y["id"] = json!("b");
        let pair = |x: &Value, y: &Value| parse(&json!({"availableCount":2,"credits":[x,y]}));
        assert!(pair(&x, &x).is_err());
        assert!(earliest(&pair(&x, &y).unwrap()).is_err());
        y["expiresAt"] = Value::Null;
        assert_eq!(earliest(&pair(&y, &x).unwrap()).unwrap().unwrap().id, "a");
        for rows in [Value::Null, json!([x])] {
            assert!(parse(&json!({"availableCount":2,"credits":rows})).is_err())
        }
    }
}
