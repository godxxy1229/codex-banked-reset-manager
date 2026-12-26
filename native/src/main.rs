#![windows_subsystem = "windows"]
mod clock;
mod common;
mod controller;
mod guard;
mod model;
mod server;
mod storage;
mod tasks;
mod trust;
use common::*;
mod install;
mod lang;
mod ui;
use serde_json::{Value, json};
fn command(args: &[&str], notify: &dyn Fn(controller::Stage)) -> R<Value> {
    match args {
        ["--version"] => return Ok(json!({"version":env!("CARGO_PKG_VERSION")})),
        [] | ["ui"] | ["preview"] => ui::run(args == ["preview"])?,
        ["preflight"] => return install::check_install(false),
        ["storage"] => return storage::report(),
        // Isolate package, publisher, version and schema diagnostics from
        // sign-in, scheduling, clock checks and existing installation state.
        ["check-cli"] => {
            let home = std::env::var_os("CODEX_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default();
            let verified = trust::verify(&home, &Value::Null)?;
            let pin = verified.checked_pin()?;
            return Ok(json!({"status":"ok","cli":pin["codexVersion"],
                "publisher":pin["signerSubject"],"contract":pin["contract"]}));
        }
        ["install"] => return install::check_install(true),
        ["recover", "--check"] => return install::check_recovery(),
        ["recover", "--settings-only", "--confirm", token] => install::recover_settings(token)?,
        ["recover"] => install::recover(None)?,
        ["uninstall"] => install::uninstall()?,
        ["enable"] => controller::sync(true, notify)?,
        ["pause"] => controller::pause()?,
        ["sync", "--scheduled"] => controller::sync(false, notify)?,
        ["status"] | ["status", "--json"] => return controller::status(),
        ["doctor"] => return controller::diagnose(false),
        ["check"] => {
            if model::load()?["enabled"] == true {
                controller::sync(false, notify)?
            } else {
                return controller::diagnose(true);
            }
        }
        ["run", "--manifest", p] => guard::run(p.as_ref(), false)?,
        ["run", "--manifest", p, "--live"] => guard::run(p.as_ref(), true)?,
        _ => return Err("COMMAND"),
    }
    Ok(json!({"status":"ok"}))
}
fn main() {
    let argv: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    let r = command(&args, &|_| {});
    if let ["sync", "--scheduled"] | ["enable"] | ["pause"] | ["install"] | ["uninstall"] =
        args.as_slice()
    {
        log(args[0], r.as_ref().err().copied().unwrap_or("OK"));
    }
    if args == ["sync", "--scheduled"] && r == Err("BUSY") {
        return;
    }
    match r {
        Ok(data) => println!("{data}"),
        Err(e) => {
            println!("{}", json!({"error":e}));
            std::process::exit(1)
        }
    }
}
