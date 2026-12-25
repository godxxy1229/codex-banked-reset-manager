//! Only explicit setup or confirmed migration recovery may supply the exact
//! bytes already pinned in the policy. Preview is read-only.
use super::*;
use std::{io::Write, os::windows::fs::MetadataExt};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

// Do not follow a dangling link or mistake a failed metadata query for absence.
fn present(path: &Path) -> R<bool> {
    let dir = path.parent().ok_or("PATH")?;
    for item in [dir, path] {
        match fs::symlink_metadata(item) {
            Ok(m) => check(
                m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    && if item == dir { m.is_dir() } else { m.is_file() },
                "BINARY",
            )?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("BINARY"),
        }
    }
    Ok(true)
}

pub(super) struct Repair {
    bin: PathBuf,
    src: PathBuf,
}

impl Repair {
    pub(super) fn check_source(p: &Value, src: &Path) -> R<Option<Self>> {
        if p["schemaVersion"] != 2 || p["uninstalled"] == true {
            return Ok(None);
        }
        let bin = pinned_runner(p)?;
        if present(&bin)? {
            return Ok(None); // The usual binding check must succeed.
        }
        check(p["nativeSha256"] == hash(src)?, "RUNNER_MISMATCH")?;
        Ok(Some(Self {
            bin,
            src: src.to_owned(),
        }))
    }

    pub(super) fn path(&self) -> &Path {
        &self.bin
    }

    pub(super) fn publish(&self) -> R<()> {
        install(&self.src, Some(self)).map(drop)
    }

    /// Restore only the bytes. Never clear blocks, register a task or replay
    /// a manifest. checked_list has confirmed any absence by name. A disabled
    /// task must still have its exact original action and trigger.
    pub(super) fn restore(&self, list: &[Task], job: Option<&Job>, apply: bool) -> R<Value> {
        inventory_of(list, job)?;
        let sync = match find(list, SYNC) {
            Some(task) => verify_sync(task, Some(self.path()))?,
            None => SyncTask::Missing,
        };
        if let Some(j) = job
            && let Some(task) = find(list, &j.name)
        {
            check(!task.running, "BUSY")?;
            task.switched_on()?
                .verify_installed(self.path(), (&j.path, j.t))?;
        }
        if apply {
            self.publish()?;
        }
        let state = match sync {
            SyncTask::Ready => "ready",
            SyncTask::Disabled => "disabled",
            SyncTask::Missing => "missing",
        };
        Ok(
            json!({"ready":true,"migration":false,"repairRunner":true,"runnerOnly":true,
            "repair":null,"schedule":null,"syncState":state}),
        )
    }
}

// Keep a usable installer even if a release disappears. The two slots are
// independent of task/policy snapshots and contain no dispatch state.
const PREVIOUS: &str = "runner-previous.exe";
const CURRENT: &str = "runner-current.exe";

fn preserve(slot: &str, sha: &str) -> R<()> {
    let src = runtime(sha)?;
    check(present(&src)? && hash(&src)? == sha, "BINARY")?;
    let dst = root()?.join("backups").join(slot);
    if !present(&dst)? || hash(&dst)? != sha {
        let bytes = fs::read(&src).map_err(|_| "BACKUP")?;
        check(digest(&bytes) == sha, "BINARY")?;
        atomic(&dst, &bytes)?;
    }
    check(hash(&dst)? == sha, "BACKUP")?;
    atomic(&dst.with_extension("exe.sha256"), sha.as_bytes())
}

pub(super) fn preserve_previous(p: &Value, next: &str) -> R<()> {
    if p["schemaVersion"] == 2
        && p["uninstalled"] != true
        && let Some(old) = p["nativeSha256"].as_str()
        && old != next
    {
        preserve(PREVIOUS, old)?;
    }
    Ok(())
}

pub(super) fn preserve_current(sha: &str) -> R<()> {
    preserve(CURRENT, sha)
}

/// Only an already validated migration snapshot can select a recovery copy.
/// Neither a filename nor its checksum can supply the trusted hash.
pub(super) fn saved_runner(p: &Value) -> R<Option<Repair>> {
    let bin = pinned_runner(p)?;
    if present(&bin)? {
        binding(p)?;
        return Ok(None);
    }
    let sha = text(p, "nativeSha256")?;
    for slot in [PREVIOUS, CURRENT] {
        let src = root()?.join("backups").join(slot);
        let record = src.with_extension("exe.sha256");
        if present(&src)?
            && present(&record)?
            && fs::read(&record).is_ok_and(|s| s == sha.as_bytes())
        {
            check(hash(&src)? == sha, "RUNNER_MISMATCH")?;
            return Ok(Some(Repair { bin, src }));
        }
    }
    Err("BACKUP")
}

/// Publish a complete, verified file only if the destination is still absent.
/// A racing writer (including quarantine software) must never be overwritten.
pub(super) fn install(src: &Path, repair: Option<&Repair>) -> R<PathBuf> {
    let sha = hash(src)?;
    let bin = runtime(&sha)?;
    if let Some(repair) = repair {
        check(bin == repair.path(), "RUNNER_MISMATCH")?;
    }
    if present(&bin)? {
        check(repair.is_none(), "BINARY")?;
    } else {
        let dir = bin.parent().ok_or("PATH")?;
        // Recovery, unlike installation, does not run prepare().
        fs::create_dir_all(dir).map_err(|_| "WRITE")?;
        check(!present(&bin)?, "BINARY")?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| "WRITE")?;
        let bytes = fs::read(src).map_err(|_| "READ")?;
        check(digest(&bytes) == sha, "BINARY")?;
        tmp.write_all(&bytes)
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| "WRITE")?;
        tmp.persist_noclobber(&bin).map_err(|_| "WRITE")?;
    }
    check(hash(&bin)? == sha, "BINARY")?;
    Ok(bin)
}
