use crate::common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Security::{Cryptography::*, WinTrust::*};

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
        result.ok_or("SIGNATURE")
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
    if !pkg.exists() {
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
        if file.is_file() {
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
    let props = &p["properties"];
    let id = &props["creditId"]["type"];
    let req = p["required"].as_array().ok_or("SCHEMA")?;
    check(
        (id == &json!(["string", "null"]) || id == "string")
            && props["idempotencyKey"]["type"] == "string"
            && req.iter().any(|k| k == "idempotencyKey")
            && req.iter().all(|k| k == "creditId" || k == "idempotencyKey"),
        "SCHEMA",
    )?;
    let outcome = &r["properties"]["outcome"];
    let o = if let Some(k) = outcome["$ref"].as_str() {
        r.pointer(k.strip_prefix('#').ok_or("SCHEMA")?)
            .ok_or("SCHEMA")?
    } else {
        outcome
    };
    let mut names = Vec::new();
    for row in o["oneOf"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(o))
    {
        for val in row["enum"].as_array().ok_or("SCHEMA")? {
            names.push(val.as_str().ok_or("SCHEMA")?)
        }
    }
    names.sort();
    check(
        names == ["alreadyRedeemed", "noCredit", "nothingToReset", "reset"],
        "SCHEMA",
    )?;
    let d = &l["definitions"];
    let s = &d["RateLimitResetCreditsSummary"]["properties"];
    let c = &d["RateLimitResetCredit"]["properties"];
    check(
        s["availableCount"]["type"] == "integer"
            && s["credits"]["items"]["$ref"] == "#/definitions/RateLimitResetCredit"
            && c["id"]["type"] == "string"
            && c["grantedAt"]["type"] == "integer"
            && c["expiresAt"]["type"] == json!(["integer", "null"])
            && !c["status"].is_null()
            && !c["resetType"].is_null(),
        "SCHEMA",
    )
}
pub fn pinned(pin: &Value) -> R<()> {
    let path = Path::new(text(pin, "codexExe")?);
    check(
        path.is_absolute() && hash(path)? == text(pin, "codexSha256")?,
        "CLI_CHANGED",
    )?;
    check(publisher(path)? == text(pin, "signerSubject")?, "SIGNATURE")?;
    let v = output(hidden(path).arg("--version"), 10)?;
    check(
        String::from_utf8_lossy(&v).trim() == text(pin, "codexVersion")?,
        "CLI_CHANGED",
    )
}
pub fn verify(home: &Path) -> R<Value> {
    let (path, ver) = cli()?;
    let signer = publisher(&path)?;
    let pin = json!({"codexExe":path,"codexVersion":ver,"codexSha256":hash(&path)?,"signerSubject":signer,"codexHome":home});
    pinned(&pin)?;
    schema(&path).map_err(|_| "SCHEMA")?;
    check(cli()? == (path, ver), "CLI_CHANGED")?;
    Ok(pin)
}
#[test]
fn versions() {
    for s in ["0.143.9", "0.144.1-beta", "0.144.01", "0.177.1.0"] {
        assert!(!stable(s))
    }
    assert!(stable("0.144.1"))
}
