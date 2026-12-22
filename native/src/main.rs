#![windows_subsystem = "windows"]
mod clock;
mod common;
mod controller;
mod guard;
mod model;
mod server;
mod tasks;
mod trust;
use common::*;
mod install;
mod lang;
mod ui;
use serde_json::{Value, json};
fn command(args: &[&str], notify: &dyn Fn(controller::Stage)) -> R<Value> {
    match args {
        [] | ["ui"] | ["preview"] => ui::run(args == ["preview"])?,
        ["preflight"] => return install::check_install(false),
        ["install"] => return install::check_install(true),
        ["recover", "--check"] => return install::check_recovery(),
        ["recover", "--settings-only", "--confirm", token] => install::recover_settings(token)?,
        ["recover"] => install::recover(None)?,
        ["uninstall"] => install::uninstall()?,
        ["enable"] => controller::sync(true, notify)?,
        ["pause"] => controller::pause()?,
        ["sync", "--scheduled"] => controller::sync(false, notify)?,
        ["status"] | ["status", "--json"] => return controller::status(),
        ["doctor"] => return controller::doctor(),
        ["check"] => {
            if model::load()?["enabled"] == true {
                controller::sync(false, notify)?
            } else {
                return controller::doctor();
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
