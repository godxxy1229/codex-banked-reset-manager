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

// Hash the raw bytes during both passes of an over-budget legacy sweep.
// This includes malformed and oversized lines discarded by the parser.
struct ScanReader<'a> {
    file: &'a File,
    hash: Option<&'a mut Sha256>,
}

impl Read for ScanReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        if let Some(hash) = &mut self.hash {
            hash.update(&buf[..n]);
        }
        Ok(n)
    }
}

struct Source<'a> {
    path: PathBuf,
    handle: File,
    hash: Option<Sha256>,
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
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // Use the protected handle itself. A second path open for every clean
        // legacy file is costly, and can describe a different directory entry.
        check(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0
                && info.dwFileAttributes
                    & (FILE_ATTRIBUTE_DIRECTORY
                        | FILE_ATTRIBUTE_DEVICE
                        | FILE_ATTRIBUTE_READONLY
                        | FILE_ATTRIBUTE_REPARSE_POINT)
                    == 0
                && info.nNumberOfLinks == 1,
            "LOG",
        )?;
        let modified = info.ftLastWriteTime;
        let ticks = (modified.dwHighDateTime as u64) << 32 | modified.dwLowDateTime as u64;
        Ok(Self {
            path,
            handle: file,
            hash: None,
            before: file_stamp(&info),
            replaceable,
            size: (info.nFileSizeHigh as u64) << 32 | info.nFileSizeLow as u64,
            // FILETIME is in 100 ns ticks since 1601, not Unix seconds.
            fallback: ((ticks / 10_000_000) as i64 - 11_644_473_600).max(-1),
            pending,
            oldest: i64::MAX,
            dirty: false,
        })
    }

    // Stream bounded lines. A failed read invalidates this entire source.
    fn scan(&mut self, at: i64, limit: usize, mut visit: impl FnMut(i64, &[u8]) -> R<()>) -> R<()> {
        let cutoff = at.saturating_sub(KEEP_SECONDS);
        // The handle excludes writers. Read exactly its known length so a
        // lock past EOF cannot turn a failed append into a failed inspection.
        let input = ScanReader {
            file: &self.handle,
            hash: self.hash.as_mut(),
        };
        let mut reader = BufReader::new(input.take(self.size));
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
        check(reader.into_inner().limit() == 0, "LOG")?;
        if !self.pending.is_empty() {
            self.oldest = self.oldest.min(at);
            // Reserve the new event even when a legacy clock was ahead.
            // No parsed RFC3339 timestamp or FILETIME can reach this key.
            visit(i64::MAX, self.pending)?;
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

    fn apply(mut self, at: i64, limit: usize, boundary: i64, skip: &mut u64) -> R<()> {
        let update = self.stage(at, limit, boundary, skip)?;
        self.commit(update)
    }

    // Keep the source protected until a complete replacement is synced. No
    // output file is needed for a deletion or an ordinary append.
    fn stage(&mut self, at: i64, limit: usize, boundary: i64, skip: &mut u64) -> R<Update> {
        if !self.dirty && (self.oldest > boundary || (self.oldest == boundary && *skip == 0)) {
            return Ok(Update::Keep);
        }
        if self.oldest == i64::MAX && self.hash.is_none() {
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
            synced(tmp)
        } else {
            Ok(Update::Delete)
        }
    }

    fn commit(mut self, update: Update) -> R<()> {
        match update {
            Update::Keep => return self.handle.write_all(self.pending).map_err(|_| "WRITE"),
            Update::Replace(tmp) => {
                drop(self.handle);
                let before = stamp(&self.path)?;
                check(before == Some(self.before), "BUSY")?;
                return replace_from(tmp, &self.path, Ok(before), std::thread::sleep);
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

fn synced(tmp: tempfile::NamedTempFile) -> R<Update> {
    tmp.as_file().sync_all().map_err(|_| "WRITE")?;
    Ok(Update::Replace(tmp))
}

// Only an over-budget sweep needs a gap between reading and rewriting a
// legacy file. Retain the identity and scan result, never a file or a temp.
struct Scanned {
    path: PathBuf,
    before: [u32; 7],
    changed: i64,
    content: [u8; 32],
    oldest: i64,
    dirty: bool,
}

fn change_time(file: &File) -> R<i64> {
    // A fast metadata check. Multiple writes can share a clock tick.
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    check(
        unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut info as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        } != 0,
        "LOG",
    )?;
    Ok(info.ChangeTime)
}

impl Scanned {
    fn inspect(path: PathBuf, at: i64, limit: usize, budget: &mut Budget) -> R<Self> {
        let mut file = Source::open(path, &[])?;
        let changed = change_time(&file.handle)?;
        file.hash = Some(Sha256::new());
        file.inspect(at, limit, true, budget)?;
        Ok(Self {
            path: file.path,
            before: file.before,
            changed,
            content: file.hash.ok_or("LOG")?.finalize().into(),
            oldest: file.oldest,
            dirty: file.dirty,
        })
    }

    fn apply(self, at: i64, limit: usize, boundary: i64, skip: &mut u64) -> R<()> {
        if !self.dirty && (self.oldest > boundary || (self.oldest == boundary && *skip == 0)) {
            return Ok(());
        }
        let mut file = Source::open(self.path, &[])?;
        check(
            file.before == self.before && change_time(&file.handle)? == self.changed,
            "BUSY",
        )?;
        file.oldest = self.oldest;
        file.dirty = self.dirty;
        file.hash = Some(Sha256::new());
        let mut remaining = *skip;
        let update = file.stage(at, limit, boundary, &mut remaining)?;
        let content: [u8; 32] = file.hash.take().ok_or("LOG")?.finalize().into();
        check(content == self.content, "BUSY")?;
        file.commit(update)?;
        *skip = remaining;
        Ok(())
    }
}

fn expire(files: &[(PathBuf, u64)], at: i64, limit: usize) -> R<()> {
    let mut result = Ok(());
    // All files together fit the byte limit. Reuse one buffer per worker to
    // avoid reading and parsing mixed legacy rows again after inspection.
    let mut kept = Vec::new();
    for (path, listed) in files {
        let saved = Source::open(path.clone(), &[]).and_then(|mut file| {
            check(file.size == *listed, "BUSY")?;
            kept.clear();
            file.scan(at, limit, |_, line| {
                kept.extend_from_slice(line);
                Ok(())
            })?;
            if !file.dirty {
                return Ok(());
            }
            if kept.is_empty() {
                return file.commit(Update::Delete);
            }
            let dir = path.parent().ok_or("PATH")?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| "WRITE")?;
            tmp.write_all(&kept).map_err(|_| "WRITE")?;
            file.commit(synced(tmp)?)
        });
        if let Err(err) = saved {
            result = Err(err);
        }
    }
    result
}

// Independent age-only replacements can overlap the disk waits for sync_all.
// Keep small directories on the caller, and cap larger sweeps at four files.
fn expire_legacy(files: &[(PathBuf, u64)], at: i64, limit: usize) -> R<()> {
    if files.len() < 128 {
        return expire(files, at, limit);
    }
    std::thread::scope(|scope| {
        let (local, rest) = files.split_at(files.len().div_ceil(4));
        let mut workers = Vec::new();
        let mut result = Ok(());
        for batch in rest.chunks(local.len()) {
            let run = move || expire(batch, at, limit);
            match std::thread::Builder::new().spawn_scoped(scope, run) {
                Ok(worker) => workers.push(worker),
                Err(_) => result = result.and(run()),
            }
        }
        result = result.and(expire(local, at, limit));
        for worker in workers {
            result = result.and(worker.join().unwrap_or(Err("LOG")));
        }
        result
    })
}

fn maintain(dir: &Path, at: i64, limit: usize, pending: &[u8]) -> R<()> {
    check(pending.len() <= limit, "LOG")?;
    let mut result = Ok(());
    let mut has_native = !pending.is_empty();
    let mut legacy = Vec::new();
    // Windows directory entries already contain sizes. Include a possible
    // missing newline and use the actual open handle for the native length.
    let mut bytes = pending.len() as u64 + 1;
    for entry in fs::read_dir(dir).map_err(|_| "LOG")? {
        let entry = entry.map_err(|_| "LOG")?;
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == NATIVE) {
            has_native = true;
        } else if managed(&path) {
            let size = entry.metadata().map_or(u64::MAX, |m| m.len());
            bytes = bytes.saturating_add(size);
            legacy.push((path, size));
        }
    }
    let mut budget = Budget::default();
    let mut native = None;
    if has_native {
        let opened = Source::open(dir.join(NATIVE), pending).and_then(|mut file| {
            bytes = bytes.saturating_add(file.size);
            file.inspect(at, limit, bytes > limit as u64, &mut budget)?;
            Ok(file)
        });
        match opened {
            Ok(file) => native = Some(file),
            Err(err) => result = Err(err),
        }
    }

    if bytes <= limit as u64 {
        // Only age matters. Finish the native write first, then handle each
        // legacy source under one uninterrupted lock with no timestamp index.
        if let Some(file) = native {
            file.apply(at, limit, i64::MIN, &mut 0)?;
        }
        return result.and(expire_legacy(&legacy, at, limit));
    }

    // Break second-level ties in a stable order: legacy filenames, then
    // native, preserving row order within each. Commit native first even if
    // the excess at the boundary spans both groups.
    legacy.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut prior = Budget::default();
    let mut scanned = Vec::new();
    for (path, _) in legacy {
        match Scanned::inspect(path, at, limit, &mut prior) {
            Ok(file) => scanned.push(file),
            Err(err) => result = Err(err),
        }
    }
    for (&time, &size) in &prior.times {
        budget.add(time, size, limit as u64);
    }
    let boundary = budget.times.first_key_value().map_or(i64::MIN, |(&t, _)| t);
    let mut skip = budget.bytes.saturating_sub(limit as u64);
    let mut native_skip = skip.saturating_sub(prior.times.get(&boundary).copied().unwrap_or(0));
    drop((budget, prior));
    if let Some(file) = native {
        file.apply(at, limit, boundary, &mut native_skip)?;
    }
    for file in scanned {
        // A changed or unreadable source invalidates the remaining tie
        // allocation. Never transfer its eviction to the next file.
        file.apply(at, limit, boundary, &mut skip)?;
    }
    result
}

#[cfg(test)]
mod tests;
