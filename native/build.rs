use std::{env, fs, path::PathBuf, process::Command};

// Prefer the active developer prompt, then the latest installed x64 Windows SDK.
fn compiler() -> PathBuf {
    let path = env::var_os("PATH").unwrap_or_default();
    if let Some(rc) = env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("rc.exe"))
        .find(|rc| rc.is_file())
    {
        return rc;
    }
    let sdk = env::var_os("WindowsSdkDir")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("ProgramFiles(x86)").expect("Windows SDK required"))
                .join(r"Windows Kits\10")
        });
    fs::read_dir(sdk.join("bin"))
        .expect("Install the Windows SDK or put rc.exe on PATH")
        .flatten()
        .filter_map(|entry| {
            let version = entry
                .file_name()
                .to_str()?
                .split('.')
                .map(str::parse::<u32>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            let rc = entry.path().join(r"x64\rc.exe");
            rc.is_file().then_some((version, rc))
        })
        .max()
        .expect("Missing x64 Windows SDK resource compiler")
        .1
}

fn main() {
    println!("cargo:rerun-if-changed=manager.rc");
    println!("cargo:rerun-if-changed=manager.manifest");
    println!("cargo:rerun-if-changed=clock.ico");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("manager.res");
    let result = Command::new(compiler())
        .args(["/nologo", "/fo"])
        .arg(&out)
        .arg("manager.rc")
        .status()
        .expect("Failed to run the Windows resource compiler");
    assert!(result.success(), "Could not compile manager.rc");
    println!("cargo:rustc-link-arg={}", out.display());
}
