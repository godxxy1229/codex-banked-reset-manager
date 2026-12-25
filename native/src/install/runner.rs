//! A missing native runner can only be supplied by an explicit installation
//! of the exact bytes already pinned in the policy. Preview is read-only.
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

pub(super) struct Repair(PathBuf);

impl Repair {
    pub(super) fn check_source(p: &Value, src: &Path) -> R<Option<Self>> {
        if p["schemaVersion"] != 2 || p["uninstalled"] == true {
            return Ok(None);
        }
        let sha = text(p, "nativeSha256")?;
        let bin = runtime(sha)?;
        if present(&bin)? {
            return Ok(None); // The usual binding check must succeed.
        }
        // Keep the policy requirements of model::binding even without a file.
        check(
            p["enabled"].is_boolean()
                && valid_hash(text(p, "accountEmailSha256")?)
                && p["quarantine"].is_array()
                && p.get("currentJob").is_some()
                && p.get("blocked").is_some(),
            "POLICY",
        )?;
        check(hash(src)? == sha, "RUNNER_MISMATCH")?;
        Ok(Some(Self(bin)))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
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
        let mut tmp =
            tempfile::NamedTempFile::new_in(bin.parent().ok_or("PATH")?).map_err(|_| "WRITE")?;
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
