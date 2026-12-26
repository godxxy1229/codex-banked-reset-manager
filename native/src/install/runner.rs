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
            None => TaskState::Missing,
        };
        let consume = match job {
            None => None,
            Some(j) => {
                let task = find(list, &j.name);
                check(task.is_none_or(|t| !t.running), "BUSY")?;
                Some(consume_state(task, self.path(), j)?)
            }
        };
        if apply {
            self.publish()?;
        }
        Ok(
            json!({"ready":true,"migration":false,"repairRunner":true,"runnerOnly":true,
            "repair":null,"schedule":null,"syncState":sync.label(),"consumeState":consume.map(TaskState::label)}),
        )
    }
}

fn consume_state(task: Option<&Task>, bin: &Path, job: &Job) -> R<TaskState> {
    let Some(task) = task else {
        return Ok(TaskState::Missing);
    };
    task.switched_on()?
        .verify_installed(bin, (&job.path, job.t))?;
    Ok(if task.enabled {
        TaskState::Ready
    } else {
        TaskState::Disabled
    })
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

pub(super) fn previous_sha(p: &Value) -> Option<&str> {
    if p["schemaVersion"] == 2 && p["uninstalled"] != true {
        p["nativeSha256"].as_str()
    } else {
        None
    }
}

pub(super) fn preserve_previous(p: &Value, next: &str) -> R<()> {
    if let Some(old) = previous_sha(p).filter(|&old| old != next) {
        preserve(PREVIOUS, old)?;
    }
    Ok(())
}

pub(super) fn preserve_current(sha: &str) -> R<()> {
    preserve(CURRENT, sha)
}

fn verified_copy(slot: &str, sha: &str) -> R<Option<PathBuf>> {
    let src = root()?.join("backups").join(slot);
    let record = src.with_extension("exe.sha256");
    if !present(&src)?
        || !present(&record)?
        || fs::read(record).map_err(|_| "BACKUP")? != sha.as_bytes()
    {
        return Ok(None);
    }
    check(hash(&src)? == sha, "RUNNER_MISMATCH")?;
    Ok(Some(src))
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
        if let Some(src) = verified_copy(slot, sha)? {
            return Ok(Some(Repair { bin, src }));
        }
    }
    Err("BACKUP")
}

/// Validate the target once per snapshot read, including the final read
/// before applying. The target is evidence only. Never publish it on rollback.
pub(super) fn update_target(snapshot: &Value, p: &Value, repair: Option<&Repair>) -> R<PathBuf> {
    let old = previous_sha(p);
    check(
        snapshot.get("previousNativeSha256") == Some(&json!(old)),
        "BACKUP",
    )?;
    let sha = text(snapshot, "targetNativeSha256").map_err(|_| "BACKUP")?;
    let bin = runtime(sha).map_err(|_| "BACKUP")?;
    if old == Some(sha) {
        // saved_runner has already verified this identical version.
        return Ok(bin);
    }
    if present(&bin)? {
        check(hash(&bin)? == sha, "RECOVERY_CHANGED")?;
    } else {
        verified_copy(CURRENT, sha)?.ok_or("BACKUP")?;
        if let Some(old) = old {
            // When A is also absent, saved_runner already read and hashed A.
            if let Some(repair) = repair {
                check(
                    repair.src == root()?.join("backups").join(PREVIOUS),
                    "BACKUP",
                )?;
            } else {
                verified_copy(PREVIOUS, old)?.ok_or("BACKUP")?;
            }
        }
    }
    Ok(bin)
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
