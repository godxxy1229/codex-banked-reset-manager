//! Retention is shared by the native manager and its legacy Windows JSONL files.
//! Only the log writer runs maintenance; previews and status queries never do.
use super::*;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, BufWriter, Seek},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
};

const MAX_BYTES: usize = 2_000_000;
const KEEP_SECONDS: i64 = 90 * 86_400;
const NATIVE: &str = "native.jsonl";

pub fn log(event: &str, code: &str) {
    // Logging must never change a dispatch outcome.
    if let Ok(base) = root() {
        let _ = record(&base, event, code, now());
    }
}

fn regular(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn record(base: &Path, event: &str, code: &str, at: i64) -> R<()> {
    let dir = base.join("logs");
    fs::create_dir_all(&dir).map_err(|_| "WRITE")?;
    check(
        regular(&fs::symlink_metadata(&dir).map_err(|_| "LOG")?),
        "LOG",
    )?;
    // Separate from controller/dispatch locks. Serialize append and compaction.
    let mut retries = 20;
    let _guard = loop {
        match lock(&base.join("state").join("logs.lock")) {
            Err("BUSY") if retries > 0 => {
                retries -= 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            result => break result?,
        }
    };
    let row = serde_json::json!({"atUtc":utc(at),"event":event,"code":code});
    maintain(&dir, at, MAX_BYTES, format!("{row}\n").as_bytes())
}

fn managed(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(NATIVE | "manager.jsonl")
    ) || (path.extension().is_some_and(|ext| ext == "jsonl")
        && path
            .file_stem()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.len() == 36 && uuid::Uuid::parse_str(n).is_ok()))
}

// Keep only timestamps that can intersect the newest bytes. Count bytes per
// second, even for millions of malformed rows with the same fallback mtime.
#[derive(Default)]
struct Budget {
    bytes: u64,
    times: BTreeMap<i64, u64>,
}

impl Budget {
    fn add(&mut self, at: i64, size: u64, limit: u64) {
        *self.times.entry(at).or_default() += size;
        self.bytes += size;
        while let Some(oldest) = self.times.first_entry() {
            if self.bytes - oldest.get() < limit {
                break;
            }
            self.bytes -= oldest.remove();
        }
    }
}

// Only bypass the general JSON parser for the exact unescaped native shape.
// Extra keys (including duplicate atUtc), escapes and legacy rows take the
// normal parser so invalid JSON still falls back to the file's mtime.
fn native_time(line: &[u8]) -> Option<i64> {
    let row = std::str::from_utf8(line)
        .ok()?
        .strip_prefix("{\"atUtc\":\"")?
        .strip_suffix("\"}\n")?;
    let (at, rest) = row.split_once("\",\"code\":\"")?;
    let (code, event) = rest.split_once("\",\"event\":\"")?;
    if at.len() != 20
        || !at.ends_with('Z')
        || !code
            .bytes()
            .chain(event.bytes())
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
    {
        return None;
    }
    epoch(at).ok()
}

struct Source<'a> {
    path: PathBuf,
    handle: File,
    before: [u32; 7],
    replaceable: bool,
    size: u64,
    fallback: i64,
    pending: &'a [u8],
    oldest: i64,
    dirty: bool,
}

enum Update {
    Keep,
    Replace(tempfile::NamedTempFile),
    Delete,
}

impl<'a> Source<'a> {
    fn open(path: PathBuf, pending: &'a [u8]) -> R<Self> {
        // Hold writers out until commit. Request delete access now so a viewer
        // that prevents replacement cannot block cleanup of unrelated files.
        let append = !pending.is_empty();
        let access = FILE_GENERIC_READ | if append { FILE_APPEND_DATA } else { 0 };
        let mut options = OpenOptions::new();
        options
            .read(true)
            .append(append)
            .create(append)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let (file, replaceable) = match options.access_mode(access | DELETE).open(&path) {
            Ok(file) => (file, true),
            Err(_) if append => (
                options.access_mode(access).open(&path).map_err(|_| "LOG")?,
                false,
            ),
            Err(_) => return Err("LOG"),
        };
        let meta = file.metadata().map_err(|_| "LOG")?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        check(
            meta.is_file()
                && regular(&meta)
                && unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0
                && info.nNumberOfLinks == 1,
            "LOG",
        )?;
        let before = stamp(&path)?.ok_or("LOG")?;
        let modified = meta.modified().map_err(|_| "LOG")?;
        Ok(Self {
            path,
            handle: file,
            before,
            replaceable,
            size: meta.len(),
            fallback: modified
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(-1, |d| d.as_secs() as i64),
            pending,
            oldest: i64::MAX,
            dirty: false,
        })
    }

    // Stream bounded lines. A failed read invalidates this entire source.
    fn scan(&mut self, at: i64, limit: usize, mut visit: impl FnMut(i64, &[u8]) -> R<()>) -> R<()> {
        let cutoff = at.saturating_sub(KEEP_SECONDS);
        let mut reader = BufReader::new(&self.handle);
        let mut line = Vec::new();
        let mut previous = Vec::new();
        let mut time = self.fallback;
        loop {
            line.clear();
            let count = reader
                .by_ref()
                .take(limit as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|_| "LOG")?;
            if count == 0 {
                break;
            }
            if line.last() != Some(&b'\n') {
                if count > limit {
                    reader.skip_until(b'\n').map_err(|_| "LOG")?;
                } else if !self.pending.is_empty() {
                    line.push(b'\n');
                    self.dirty = true;
                }
            }
            if line.len() > limit || line.iter().all(u8::is_ascii_whitespace) {
                self.dirty = true;
                continue;
            }
            if line != previous {
                time = native_time(&line)
                    .or_else(|| {
                        let row = serde_json::from_slice::<Value>(&line).ok()?;
                        epoch(row["atUtc"].as_str()?).ok()
                    })
                    .unwrap_or(self.fallback);
                // Reuse exact, short rows without retaining a second large line.
                previous.clear();
                if line.len() <= 512 {
                    previous.extend_from_slice(&line);
                }
            }
            if time >= cutoff {
                self.oldest = self.oldest.min(time);
                visit(time, &line)?;
            } else {
                self.dirty = true;
            }
        }
        if !self.pending.is_empty() {
            self.oldest = self.oldest.min(at);
            visit(at, self.pending)?;
        }
        Ok(())
    }

    // Publish counts only after reaching EOF. A failed read must not change
    // another file's cutoff, even if the partial input was newer and larger.
    fn inspect(&mut self, at: i64, limit: usize, over_limit: bool, budget: &mut Budget) -> R<()> {
        let mut local = Budget::default();
        let index = self.replaceable && over_limit;
        self.scan(at, limit, |time, line| {
            if index {
                local.add(time, line.len() as u64, limit as u64);
            }
            Ok(())
        })?;
        if !self.replaceable {
            // A viewer may allow appends but deny replacement. Keep logging
            // only while the file needs no cleanup and the new row fits.
            if !self.dirty && self.size <= (limit - self.pending.len()) as u64 {
                self.handle.write_all(self.pending).map_err(|_| "WRITE")?;
            }
            return Err("BUSY");
        }
        if budget.times.is_empty() {
            *budget = local;
        } else {
            for (time, size) in local.times {
                budget.add(time, size, limit as u64);
            }
        }
        Ok(())
    }

    // Keep the source protected until a complete replacement is synced. No
    // output file is needed for a deletion or an ordinary append.
    fn stage(&mut self, at: i64, limit: usize, boundary: i64, skip: &mut u64) -> R<Update> {
        if !self.dirty && (self.oldest > boundary || (self.oldest == boundary && *skip == 0)) {
            return Ok(Update::Keep);
        }
        if self.oldest == i64::MAX {
            return Ok(Update::Delete);
        }
        self.handle.rewind().map_err(|_| "LOG")?;
        let mut output: Option<BufWriter<tempfile::NamedTempFile>> = None;
        let dir = self.path.parent().ok_or("PATH")?.to_owned();
        self.scan(at, limit, |time, line| {
            // At the boundary, drop whole rows in encounter order. Never fill
            // the remaining gap with an older, shorter record.
            if time == boundary && *skip > 0 {
                *skip = skip.saturating_sub(line.len() as u64);
            } else if time >= boundary {
                let writer = match &mut output {
                    Some(writer) => writer,
                    None => output.insert(BufWriter::new(
                        tempfile::NamedTempFile::new_in(&dir).map_err(|_| "WRITE")?,
                    )),
                };
                writer.write_all(line).map_err(|_| "WRITE")?;
            }
            Ok(())
        })?;
        if let Some(writer) = output {
            let tmp = writer.into_inner().map_err(|_| "WRITE")?;
            tmp.as_file().sync_all().map_err(|_| "WRITE")?;
            Ok(Update::Replace(tmp))
        } else {
            Ok(Update::Delete)
        }
    }

    fn commit(mut self, update: Update) -> R<()> {
        match update {
            Update::Keep => return self.handle.write_all(self.pending).map_err(|_| "WRITE"),
            Update::Replace(tmp) => {
                drop(self.handle);
                check(stamp(&self.path)? == Some(self.before), "BUSY")?;
                return replace(tmp, &self.path, std::thread::sleep);
            }
            Update::Delete => check(stamp(&self.path)? == Some(self.before), "BUSY")?,
        }
        // Mark the scanned handle itself for deletion. A path lookup after
        // closing it could unlink a different file.
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        check(
            unsafe {
                SetFileInformationByHandle(
                    self.handle.as_raw_handle(),
                    FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&disposition) as u32,
                )
            } != 0,
            "WRITE",
        )
    }
}

fn maintain(dir: &Path, at: i64, limit: usize, pending: &[u8]) -> R<()> {
    check(pending.len() <= limit, "LOG")?;
    let mut files = Vec::new();
    let mut result = Ok(());
    let mut native = false;
    let mut open = |path, row| match Source::open(path, row) {
        Ok(file) => files.push(file),
        Err(err) => result = Err(err),
    };
    for entry in fs::read_dir(dir).map_err(|_| "LOG")?.flatten() {
        let path = entry.path();
        if !managed(&path) {
            continue;
        }
        if path.file_name().is_some_and(|n| n == NATIVE) {
            native = true;
            open(path, pending);
        } else {
            open(path, &[]);
        }
    }
    if !native && !pending.is_empty() {
        open(dir.join(NATIVE), pending);
    }

    // Allow one byte for a missing final newline. If even the raw files fit,
    // the age check needs no timestamp index.
    let bytes = files
        .iter()
        .fold(pending.len() as u64 + 1, |n, f| n.saturating_add(f.size));
    let mut budget = Budget::default();
    files.retain_mut(
        |file| match file.inspect(at, limit, bytes > limit as u64, &mut budget) {
            Ok(()) => true,
            Err(err) => {
                result = Err(err);
                false
            }
        },
    );

    let boundary = budget.times.first_key_value().map_or(i64::MIN, |(&t, _)| t);
    let mut skip = budget.bytes.saturating_sub(limit as u64);
    drop(budget);
    // Never evict legacy data on behalf of an event we failed to save.
    // Prepare in scan order for ties, then commit the native write first.
    let mut legacy = Vec::new();
    for mut file in files {
        let staged = file.stage(at, limit, boundary, &mut skip);
        if !file.pending.is_empty() {
            file.commit(staged?)?;
        } else {
            match staged {
                Err(err) => result = Err(err),
                Ok(Update::Keep) => {}
                Ok(update) => legacy.push((file, update)),
            }
        }
    }
    for (file, update) in legacy {
        if let Err(err) = file.commit(update) {
            result = Err(err);
        }
    }
    result
}

#[cfg(test)]
mod tests;
