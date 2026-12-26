//! On-demand inventory only. Never invoked from the tray, sync or guard.
//! Nothing in this report authorizes deletion, execution or recovery.
use crate::{common::*, model, tasks::Tasks};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::Read,
    os::windows::{fs::MetadataExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    },
    System::Diagnostics::ToolHelp::*,
};

// Only archived Windows x64 packages matched to the published SHA256SUMS
// can enter the estimate. A self-consistent filename alone proves no origin.
const RELEASES: &[&str] = &[
    "4a18ba28274ff54daa19dd994bbe0df10c7795e88dcea7e235dc7a836667af80", // Actions run 50810106998
    "eaeea7e1cb7f7fe93ef390ece4f53e3913471104bbab7c5376ed21e93d363a9c", // Actions run 51099185547
    "79a18150161649e4c30f3304935f86d485652bbe5948e8b463b3a6fab6db635e", // Actions run 51510167955
    "5fcc57962db1750fae40cdeaa42a9ca7add732f52ce107a4cc3e78640a005f79", // Actions run 51528528408
    "8f80ce93c26d5ddea9ab05de7ea2b79ab165ed10023def02d7eb229ee0b7cbc5", // Actions run 51848075464
    "0addda99cff80e0ff299014f92ec33eaf14d5fec971b4a4122dbfc63317fe0a8", // Actions run 51858459262
    "18d00e01848d59159bb9d230630194cc66af4b0b1d46e14932e9a01f35dc848d", // v3.0.0-beta.12
];

type Candidates = BTreeMap<String, u64>;

fn exclude(files: &mut Candidates, evidence: &str) {
    let lower = evidence.to_ascii_lowercase();
    files.retain(|sha, _| !lower.contains(sha.as_str()));
}

fn running(files: &mut Candidates) -> R<()> {
    // Check leaf names only. Never collect paths, arguments, users or PIDs.
    unsafe {
        let h = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        check(h != INVALID_HANDLE_VALUE, "PROCESSES")?;
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of_val(&entry) as u32;
        let mut ok = Process32FirstW(h, &mut entry);
        let found = ok != 0;
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.len() >= 64 {
                exclude(files, &name);
            }
            ok = Process32NextW(h, &mut entry);
        }
        let complete = GetLastError() == ERROR_NO_MORE_FILES;
        CloseHandle(h);
        check(complete && found, "PROCESSES")
    }
}

#[cfg(test)]
mod tests;

fn ordinary(path: &Path) -> R<Metadata> {
    let info = fs::symlink_metadata(path).map_err(|_| "READ")?;
    check(
        info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "STORAGE_LINK",
    )?;
    Ok(info)
}

fn verified(path: &Path, sha: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) != 0 })
        && info.nNumberOfLinks == 1
        && hash_reader(file).is_ok_and(|x| x == sha)
}

fn protect_backups(dir: &Path, files: &mut Candidates) -> R<()> {
    // Even completed snapshots may name previous targets in archived
    // scheduler XML or shortcuts. Read bounded copies without following links.
    for item in fs::read_dir(dir).map_err(|_| "BACKUP")? {
        let path = item.map_err(|_| "BACKUP")?.path();
        if !ordinary(&path)?.is_dir() {
            continue;
        }
        check(path.join("snapshot.json").is_file(), "BACKUP")?;
        for copy in fs::read_dir(path).map_err(|_| "BACKUP")? {
            let copy = copy.map_err(|_| "BACKUP")?.path();
            check(ordinary(&copy)?.is_file(), "BACKUP")?;
            let mut data = Vec::new();
            let limit = 2 * 1024 * 1024;
            File::open(&copy)
                .map_err(|_| "BACKUP")?
                .take(limit + 1)
                .read_to_end(&mut data)
                .map_err(|_| "BACKUP")?;
            check(data.len() as u64 <= limit, "BACKUP")?;
            if copy.file_name().is_some_and(|n| n == "1") {
                // Slot 1 is the shortcut (ASCII and/or UTF-16LE).
                data.retain(|&b| b != 0);
                exclude(files, &String::from_utf8_lossy(&data));
            } else {
                let record: Value = serde_json::from_slice(&data).map_err(|_| "BACKUP")?;
                check(record.is_object(), "BACKUP")?;
                exclude(files, &record.to_string());
            }
        }
    }
    Ok(())
}

fn estimate(files: &mut Candidates, live: impl FnOnce(&mut Candidates) -> R<()>) -> R<u64> {
    if files.is_empty() {
        return Ok(0);
    }
    let dir = root()?;
    ordinary(&dir.join("state"))?;
    check(
        !model::marker()?.try_exists().map_err(|_| "READ")?,
        "MIGRATION",
    )?;
    let policy = read(&model::policy()?)?;
    let active = model::binding(&policy)?;
    check(
        policy["uninstalled"] != true && policy["blocked"].is_null(),
        "POLICY",
    )?;
    exclude(files, &policy.to_string());
    let backup = dir.join("backups");
    ordinary(&backup)?;
    for name in ["runner-current.exe", "runner-previous.exe"] {
        let path = backup.join(name);
        check(ordinary(&path)?.is_file(), "BACKUP")?;
        let sha = hash(&path)?;
        let stamp = path.with_extension("exe.sha256");
        check(
            ordinary(&stamp)?.len() == 64
                && fs::read_to_string(stamp).map_err(|_| "BACKUP")? == sha,
            "BACKUP",
        )?;
        if name == "runner-current.exe" {
            check(active == model::runtime(&sha)?, "BACKUP")?;
        }
        files.remove(&sha);
    }
    protect_backups(&backup, files)?;
    let manifests = dir.join("manifests");
    ordinary(&manifests)?;
    for entry in fs::read_dir(&manifests).map_err(|_| "READ")? {
        let path = entry.map_err(|_| "READ")?.path();
        if path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
        {
            check(ordinary(&path)?.is_file(), "READ")?;
            let job = read_manifest(&path)?;
            check(job.is_object() && job["state"].is_string(), "JOB")?;
            if job["schemaVersion"] == 4 {
                check(valid_hash(text(&job, "nativeSha256")?), "JOB")?;
            }
            exclude(files, &job.to_string());
        }
    }
    live(files)?;
    check(
        read(&model::policy()?)? == policy && !model::marker()?.try_exists().map_err(|_| "READ")?,
        "BUSY",
    )?;
    Ok(files.values().sum())
}

fn inventory(releases: &[&str], live: impl FnOnce(&mut Candidates) -> R<()>) -> R<Value> {
    let runners = root()?.join("runners");
    let mut files = Candidates::new();
    let (mut count, mut bytes) = (0u64, 0u64);
    if runners.try_exists().map_err(|_| "READ")? {
        ordinary(&runners)?;
        for item in fs::read_dir(runners).map_err(|_| "READ")? {
            let path = item.map_err(|_| "READ")?.path();
            if !path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
            {
                continue;
            }
            let info = ordinary(&path)?;
            if !info.is_file() {
                continue;
            }
            count += 1;
            bytes = bytes.checked_add(info.len()).ok_or("SIZE")?;
            if let Some(sha) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("CodexResetManager-"))
                && releases.contains(&sha)
                && verified(&path, sha)
            {
                files.insert(sha.to_owned(), info.len());
            }
        }
    }
    let amount = estimate(&mut files, live);
    Ok(json!({"runnerFiles":count,"runnerBytes":bytes,
              "reclaimableBytes":amount.ok(),"unavailableReason":amount.err()}))
}

pub fn report() -> R<Value> {
    inventory(RELEASES, |files| {
        for task in Tasks::open(false)?.list()? {
            check(!task.xml.is_empty(), "TASK_XML")?;
            exclude(files, &task.xml);
        }
        running(files)
    })
}
