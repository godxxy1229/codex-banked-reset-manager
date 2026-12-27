use crate::{common::*, server::Outcome};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Security::{Cryptography::*, WinTrust::*};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_SHARE_READ, GetFileInformationByHandle,
};

fn path_error(error: std::io::Error, fallback: &'static str) -> &'static str {
    if error.raw_os_error() == Some(206) {
        "LONG_PATH"
    } else {
        fallback
    }
}

fn signature_error(status: i32, path_units: usize) -> &'static str {
    // The file is open with rename/delete denied. Report an explicit path error
    // separately, without reclassifying an unsigned or untrusted publisher.
    match status as u32 {
        206 | 0x8007_00ce => "LONG_PATH",
        2 | 3 | 0x8007_0002 | 0x8007_0003 if path_units >= 260 => "LONG_PATH",
        _ => "SIGNATURE",
    }
}

fn publisher(path: &Path) -> R<String> {
    let file = wide(string(path)?);
    // WinVerifyTrust owns the chain until CLOSE. Use the verified signer, not
    // an independent search of the file's certificate table.
    unsafe {
        let mut info: WINTRUST_FILE_INFO = std::mem::zeroed();
        info.cbStruct = size_of_val(&info) as _;
        info.pcwszFilePath = file.as_ptr();
        let mut data: WINTRUST_DATA = std::mem::zeroed();
        data.cbStruct = size_of_val(&data) as _;
        data.dwUIChoice = WTD_UI_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut info;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        let mut id = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let rc = WinVerifyTrust(
            -1isize as _,
            &mut id,
            (&mut data as *mut WINTRUST_DATA).cast(),
        );
        let get = || -> Option<String> {
            if rc != 0 {
                return None;
            }
            let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
            if prov.is_null() {
                return None;
            }
            let signer = WTHelperGetProvSignerFromChain(prov, 0, 0, 0);
            if signer.is_null() {
                return None;
            }
            let cert = WTHelperGetProvCertFromChain(signer, 0).as_ref()?.pCert;
            if cert.is_null() {
                return None;
            }
            let mut buf = [0u16; 256];
            let n = CertGetNameStringW(
                cert,
                CERT_NAME_ATTR_TYPE,
                0,
                c"2.5.4.3".as_ptr().cast(),
                buf.as_mut_ptr(),
                buf.len() as _,
            );
            if n <= 1 || n as usize >= buf.len() {
                return None;
            }
            let name = String::from_utf16(&buf[..n as usize - 1]).ok()?;
            matches!(name.as_str(), "OpenAI OpCo, LLC" | "OpenAI, L.L.C.").then_some(name)
        };
        let result = get();
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(
            -1isize as _,
            &mut id,
            (&mut data as *mut WINTRUST_DATA).cast(),
        );
        result.ok_or_else(|| signature_error(rc, file.len() - 1))
    }
}
fn stable(s: &str) -> bool {
    let parts: Vec<_> = s
        .split('.')
        .filter_map(|v| v.parse::<u32>().ok().filter(|n| n.to_string() == v))
        .collect();
    s.split('.').count() == 3 && parts.len() == 3 && parts.as_slice() >= &[0, 144, 1]
}
fn cli() -> R<(PathBuf, String)> {
    let pkg = env("APPDATA")?.join(r"npm\node_modules\@openai\codex");
    if !pkg.try_exists().map_err(|e| path_error(e, "CLI_PATH"))? {
        return Err("NO_CLI");
    }
    let package = read(&pkg.join("package.json"))?;
    let ver = text(&package, "version")?;
    check(
        package["name"] == "@openai/codex" && stable(ver),
        "CLI_VERSION",
    )?;
    let mut paths = Vec::new();
    for (arch, triple) in [("x64", "x86_64"), ("arm64", "aarch64")] {
        let platform = pkg.join(format!(r"node_modules\@openai\codex-win32-{arch}"));
        let file = platform.join(format!(r"vendor\{triple}-pc-windows-msvc\bin\codex.exe"));
        if file.try_exists().map_err(|e| path_error(e, "CLI_PATH"))? {
            check(file.is_file(), "CLI_PATH")?;
            let meta = read(&platform.join("package.json"))?;
            check(
                meta["name"] == "@openai/codex" && meta["version"] == format!("{ver}-win32-{arch}"),
                "CLI_VERSION",
            )?;
            paths.push(file)
        }
    }
    check(paths.len() == 1, "CLI_PATH")?;
    Ok((paths.remove(0), format!("codex-cli {ver}")))
}
fn schema(exe: &Path) -> R<()> {
    let dir = tempfile::tempdir().map_err(|_| "WRITE")?;
    output(
        hidden(exe)
            .args(["app-server", "generate-json-schema", "--out"])
            .arg(dir.path()),
        60,
    )?;
    let load = |file: &str| read(&dir.path().join("v2").join(format!("{file}.json")));
    let p = load("ConsumeAccountRateLimitResetCreditParams")?;
    let r = load("ConsumeAccountRateLimitResetCreditResponse")?;
    let l = load("GetAccountRateLimitsResponse")?;
    rpc_schema(&p, &r, &l)
}

fn nullable(t: &Value, ty: &str) -> bool {
    matches!(t.as_array().map(Vec::as_slice), Some([a, b])
        if (a == ty && b == "null") || (b == ty && a == "null"))
}

fn allows_credit_literal(field: &Value, defs: &Value, expected: &str) -> bool {
    let field = match field.get("$ref") {
        Some(reference) if field.get("enum").is_none() => {
            let Some(key) = reference
                .as_str()
                .and_then(|s| s.strip_prefix("#/definitions/"))
            else {
                return false;
            };
            &defs[key]
        }
        Some(_) => return false,
        None => field,
    };
    field.is_object()
        && field.get("$ref").is_none()
        && field
            .get("type")
            .is_none_or(|ty| ty == "string" || nullable(ty, "string"))
        && field.get("enum").is_none_or(|e| {
            e.as_array()
                .is_some_and(|values| values.iter().any(|v| v == expected))
        })
}

fn rpc_schema(p: &Value, r: &Value, l: &Value) -> R<()> {
    let props = &p["properties"];
    let id = &props["creditId"]["type"];
    let req = p["required"].as_array().ok_or("SCHEMA")?;
    check(
        (nullable(id, "string") || id == "string")
            && props["idempotencyKey"]["type"] == "string"
            && req.iter().any(|k| k == "idempotencyKey")
            && req.iter().all(|k| k == "creditId" || k == "idempotencyKey"),
        "SCHEMA",
    )?;
    consume_schema(r)?;
    let d = &l["definitions"];
    let s = &d["RateLimitResetCreditsSummary"]["properties"];
    let detail = &d["RateLimitResetCredit"];
    let c = &detail["properties"];
    // A new required field would fail server::parse only once a credit appears.
    if let Some(required) = detail.get("required") {
        for key in required.as_array().ok_or("SCHEMA")? {
            match key.as_str().ok_or("SCHEMA")? {
                "id" | "expiresAt" | "grantedAt" | "status" | "resetType" | "title"
                | "description" => (),
                _ => return Err("SCHEMA"),
            }
        }
    }
    check(
        s.as_object().is_some_and(|fields| fields.len() == 2)
            && s["availableCount"]["type"] == "integer"
            && s["credits"]["items"]["$ref"] == "#/definitions/RateLimitResetCredit"
            && c["id"]["type"] == "string"
            && c["grantedAt"]["type"] == "integer"
            && nullable(&c["expiresAt"]["type"], "integer")
            && allows_credit_literal(&c["status"], d, "available")
            && allows_credit_literal(&c["resetType"], d, "codexRateLimits"),
        "SCHEMA",
    )
}

fn consume_schema(r: &Value) -> R<()> {
    // The CLI can omit additionalProperties. Only the declared result field
    // is supported, even if a future CLI marks another field optional.
    check(
        r["type"] == "object"
            && r["required"] == json!(["outcome"])
            && r.get("additionalProperties").is_none_or(|v| v == false)
            && ["patternProperties", "$ref", "allOf", "anyOf", "oneOf", "if"]
                .iter()
                .all(|key| r.get(key).is_none()),
        "SCHEMA",
    )?;
    let field = Outcome::field(&r["properties"]).ok_or("SCHEMA")?;
    let outcome = match field.get("$ref") {
        Some(reference) => {
            check(
                field.get("type").is_none_or(|t| t == "string")
                    && field.get("enum").is_none()
                    && field.get("oneOf").is_none(),
                "SCHEMA",
            )?;
            let local = reference
                .as_str()
                .and_then(|s| s.strip_prefix('#'))
                .ok_or("SCHEMA")?;
            r.pointer(local).ok_or("SCHEMA")?
        }
        None => field,
    };
    let variants = match outcome.get("oneOf") {
        Some(rows) => {
            check(
                outcome.get("enum").is_none() && outcome.get("type").is_none_or(|t| t == "string"),
                "SCHEMA",
            )?;
            rows.as_array().ok_or("SCHEMA")?.as_slice()
        }
        None => std::slice::from_ref(outcome),
    };
    let mut names = Vec::new();
    for row in variants {
        check(row.get("type").is_none_or(|t| t == "string"), "SCHEMA")?;
        let values = row["enum"]
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or("SCHEMA")?;
        for val in values {
            names.push(val.as_str().ok_or("SCHEMA")?)
        }
    }
    names.sort_unstable();
    let mut supported = Outcome::VALUES.map(|(name, _)| name);
    supported.sort_unstable();
    check(names == supported, "SCHEMA")
}
// A validated handle is scoped to ONE check, never kept by the tray. Disallow
// both writes and delete/rename, including through another link to this file.
fn hold(path: &Path) -> R<File> {
    check(path.is_absolute(), "CLI_PATH")?;
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| path_error(e, "CLI_CHANGED"))
}
fn identity(f: &File) -> R<(u32, u32, u32)> {
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    check(
        unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) } != 0,
        "CLI_CHANGED",
    )?;
    Ok((i.dwVolumeSerialNumber, i.nFileIndexHigh, i.nFileIndexLow))
}
fn same(path: &Path, file: &File) -> R<()> {
    check(identity(file)? == identity(&hold(path)?)?, "CLI_CHANGED")
}
// Only a previously committed runtime can attest to a successful schema
// check. Revalidate on every upgrade, including changes to the manager.
fn reusable(policy: &Value, candidate: &Value, native: &str) -> bool {
    valid_hash(native)
        && policy["schemaVersion"] == 2
        && policy["nativeSha256"] == native
        && policy["approvedCli"] == *candidate
        && candidate["contract"] == CONTRACT
}
const CONTRACT: &str = "exact-credit-v1";
pub struct Verified {
    file: File,
    path: PathBuf,
    pub pin: Value,
}
impl Verified {
    pub fn unchanged(&self) -> R<()> {
        same(&self.path, &self.file)
    }
    pub fn checked_pin(&self) -> R<&Value> {
        let (path, version) = cli()?;
        check(
            path == self.path && self.pin["codexVersion"] == version,
            "CLI_CHANGED",
        )?;
        self.unchanged()?;
        Ok(&self.pin)
    }
}
fn verify_file(path: PathBuf, ver: &str, home: &Path, expected: Option<&Value>) -> R<Verified> {
    let file = hold(&path)?;
    let (signer, sha) = std::thread::scope(|scope| -> R<_> {
        let h = scope.spawn(|| hash_reader(&file));
        let signer = publisher(&path)?;
        Ok((signer, h.join().map_err(|_| "BINARY")??))
    })?;
    if let Some(pin) = expected {
        check(
            sha == text(pin, "codexSha256")? && signer == text(pin, "signerSubject")?,
            "CLI_CHANGED",
        )?;
    }
    same(&path, &file)?;
    let v = output(hidden(&path).arg("--version"), 10)?;
    check(String::from_utf8_lossy(&v).trim() == ver, "CLI_CHANGED")?;
    let pin = json!({"codexExe":path,"codexVersion":ver,"codexSha256":sha,"signerSubject":signer,"codexHome":home,"contract":CONTRACT});
    let checked = Verified { file, path, pin };
    checked.unchanged()?;
    Ok(checked)
}
pub fn pinned(pin: &Value) -> R<Verified> {
    verify_file(
        text(pin, "codexExe")?.into(),
        text(pin, "codexVersion")?,
        Path::new(text(pin, "codexHome")?),
        Some(pin),
    )
}
pub fn verify(home: &Path, policy: &Value) -> R<Verified> {
    let (path, ver) = cli()?;
    let verified = verify_file(path, &ver, home, None)?;
    if !reusable(policy, &verified.pin, &hash(&exe()?)?) {
        schema(&verified.path).map_err(|_| "SCHEMA")?;
    }
    verified.unchanged()?;
    Ok(verified)
}
#[test]
fn pin_cache() {
    let native = digest(b"manager");
    let pin = json!({"codexExe":"x","codexVersion":"v","codexSha256":"sha","contract":CONTRACT,"signerSubject":"signer","codexHome":"home"});
    let p = json!({"schemaVersion":2,"nativeSha256":native,"approvedCli":pin});
    assert!(reusable(&p, &pin, &native));
    for k in pin.as_object().unwrap().keys() {
        let mut changed = p.clone();
        changed["approvedCli"][k] = Value::Null;
        assert!(!reusable(&changed, &pin, &native));
    }
    assert!(!reusable(&p, &pin, &digest(b"new build")));
}
#[test]
fn immutable_handle() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("one");
    let b = tmp.path().join("two");
    std::fs::write(&a, b"1").unwrap();
    std::fs::write(&b, b"1").unwrap();
    let f = hold(&a).unwrap();
    assert!(same(&a, &f).is_ok());
    assert!(same(&b, &f).is_err());
    assert!(std::fs::write(&a, b"2").is_err());
    assert!(std::fs::rename(&a, tmp.path().join("three")).is_err());
    drop(f);
    std::fs::write(&a, b"2").unwrap();
}
#[test]
fn versions() {
    for s in ["0.143.9", "0.144.1-beta", "0.144.01", "0.177.1.0"] {
        assert!(!stable(s))
    }
    assert!(stable("0.144.1"))
}

#[cfg(test)]
mod consume_tests {
    use super::*;

    #[test]
    fn long_paths_do_not_override_signature_errors() {
        assert_eq!(signature_error(0x8007_00ceu32 as i32, 255), "LONG_PATH");
        assert_eq!(signature_error(0x8007_0002u32 as i32, 259), "SIGNATURE");
        assert_eq!(signature_error(0x8007_0002u32 as i32, 260), "LONG_PATH");
        for status in [0, 0x800b_0100u32 as i32, 0x8009_6010u32 as i32] {
            assert_eq!(signature_error(status, 305), "SIGNATURE");
        }
        assert_eq!(
            path_error(std::io::Error::from_raw_os_error(206), "CLI_CHANGED"),
            "LONG_PATH"
        );
        assert_eq!(
            path_error(std::io::Error::from_raw_os_error(5), "CLI_CHANGED"),
            "CLI_CHANGED"
        );
    }

    #[test]
    fn shared_credit_contract() {
        let cases: Value =
            serde_json::from_str(include_str!("../../tests/credit_contract.json")).unwrap();
        for case in cases["runtime"].as_array().unwrap() {
            let rows = crate::server::parse(&case[1]);
            if case[0] == true {
                assert_eq!(
                    rows.unwrap().len(),
                    case[1]["credits"].as_array().unwrap().len(),
                    "{case}"
                );
            } else {
                assert!(matches!(rows, Err("LIST")), "{case}");
            }
        }
        for case in cases["schema"].as_array().unwrap() {
            let p = json!({"required":["idempotencyKey"], "properties":{
                "creditId":{"type":case[1]}, "idempotencyKey":{"type":"string"}
            }});
            let mut rates = rates(&case[2]);
            if case[3] == true {
                rates["definitions"]["RateLimitResetCreditsSummary"]["properties"]["isComplete"] =
                    json!({"type":"boolean"});
            }
            let expected = if case[0] == true {
                Ok(())
            } else {
                Err("SCHEMA")
            };
            assert_eq!(rpc_schema(&p, &response(), &rates), expected, "{case}");
        }
    }

    fn rates(expiry_type: &Value) -> Value {
        json!({"definitions":{
            "RateLimitResetCreditsSummary":{"properties":{
                "availableCount":{"type":"integer"},
                "credits":{"items":{"$ref":"#/definitions/RateLimitResetCredit"}}
            }},
            "RateLimitResetCredit":{"properties":{
                "id":{"type":"string"}, "grantedAt":{"type":"integer"},
                "expiresAt":{"type":expiry_type}, "status":{}, "resetType":{}
            }}
        }})
    }

    #[test]
    fn checks_credit_details_even_for_empty_lists() {
        let params = json!({"required":["idempotencyKey"], "properties":{
            "creditId":{"type":"string"}, "idempotencyKey":{"type":"string"}
        }});
        let mut rates = rates(&json!(["integer", "null"]));
        let defs = &mut rates["definitions"];
        defs["ResetType"] = json!({"type":["string","null"],"enum":["codexRateLimits","future"]});
        let detail = &mut defs["RateLimitResetCredit"];
        detail["required"] = json!(["status", "resetType"]);
        detail["properties"]["source"] = json!({"type":"string"});
        detail["properties"]["status"] = json!({"enum":["available","expired"]});
        detail["properties"]["resetType"] = json!({"$ref":"#/definitions/ResetType"});
        assert_eq!(rpc_schema(&params, &response(), &rates), Ok(()));
        for (pointer, value) in [
            ("/RateLimitResetCredit/required", json!(["source"])),
            (
                "/RateLimitResetCredit/properties/status/enum",
                json!(["active"]),
            ),
            ("/ResetType/enum", json!(["usage"])),
            ("/ResetType/enum", json!("codexRateLimits")),
            ("/ResetType", Value::Null),
        ] {
            let mut changed = rates.clone();
            *changed["definitions"].pointer_mut(pointer).unwrap() = value;
            assert_eq!(
                rpc_schema(&params, &response(), &changed),
                Err("SCHEMA"),
                "{pointer}"
            );
        }
    }

    fn response() -> Value {
        json!({
            "type":"object", "required":["outcome"],
            "properties":{"outcome":{"type":"string",
                "enum":["reset","alreadyRedeemed","noCredit","nothingToReset"]}}
        })
    }

    #[test]
    fn accepts_inline_and_referenced_outcomes() {
        let mut r = response();
        assert_eq!(consume_schema(&r), Ok(()));
        r["additionalProperties"] = json!(false);
        r["definitions"]["Outcome"] = r["properties"]["outcome"].take();
        r["properties"]["outcome"] = json!({"$ref":"#/definitions/Outcome"});
        assert_eq!(consume_schema(&r), Ok(()));
        r["definitions"]["Outcome"] = json!({"oneOf":[
            {"type":"string","enum":["reset"]},
            {"type":"string","enum":["nothingToReset","noCredit","alreadyRedeemed"]}
        ]});
        assert_eq!(consume_schema(&r), Ok(()));
        r["definitions"]["Outcome"]["oneOf"][0]["enum"] = json!(["reset", "future"]);
        assert_eq!(consume_schema(&r), Err("SCHEMA"));
    }

    #[test]
    fn rejects_extra_or_missing_fields_before_dispatch() {
        let mut r = response();
        r["properties"]["requestId"] = json!({"type":"string"});
        assert_eq!(consume_schema(&r), Err("SCHEMA"));
        r["required"] = json!(["outcome", "requestId"]);
        assert_eq!(consume_schema(&r), Err("SCHEMA"));
        let mut r = response();
        r.as_object_mut().unwrap().remove("required");
        assert_eq!(consume_schema(&r), Err("SCHEMA"));
        for required in [
            json!([]),
            json!(["requestId"]),
            json!(["outcome", "requestId"]),
            json!(["outcome", "outcome"]),
        ] {
            r["required"] = required;
            assert_eq!(consume_schema(&r), Err("SCHEMA"));
        }
        for (key, value) in [
            ("properties", json!({})),
            ("type", json!("array")),
            ("additionalProperties", json!(true)),
            ("patternProperties", json!({".*":{"type":"string"}})),
            ("allOf", json!([{"required":["requestId"]}])),
        ] {
            let mut r = response();
            r[key] = value;
            assert_eq!(consume_schema(&r), Err("SCHEMA"));
        }
    }

    #[test]
    fn rejects_unsupported_or_incomplete_outcomes() {
        for unsupported in [
            json!({"$ref":"#/definitions/Missing"}),
            json!({"enum":["reset","alreadyRedeemed","noCredit"]}),
            json!({"enum":["reset","alreadyRedeemed","noCredit","future"]}),
            json!({"enum":["reset","alreadyRedeemed","noCredit","nothingToReset","reset"]}),
            json!({"enum":["reset","alreadyRedeemed","noCredit",null]}),
        ] {
            let mut r = response();
            r["properties"]["outcome"] = unsupported;
            assert_eq!(consume_schema(&r), Err("SCHEMA"));
        }
    }
}
