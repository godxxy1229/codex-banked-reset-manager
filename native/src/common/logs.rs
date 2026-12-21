//! Retention is shared by the native manager and its legacy Windows JSONL files.
//! Only the log writer runs maintenance; previews and status queries never do.
use super::*;
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    io::{BufRead, BufReader},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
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
    let path = dir.join(NATIVE);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| "WRITE")?;
    check(regular(&file.metadata().map_err(|_| "LOG")?), "LOG")?;
    let row = serde_json::json!({"atUtc":utc(at),"event":event,"code":code});
    file.write_all(format!("{row}\n").as_bytes())
        .map_err(|_| "WRITE")?;
    drop(file);
    trim(&dir, at, MAX_BYTES)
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

fn trim(dir: &Path, at: i64, limit: usize) -> R<()> {
    let mut files = Vec::new();
    let mut newest = BinaryHeap::new();
    let mut total = 0;
    let mut cutoff = at - KEEP_SECONDS;
    let mut seq = 0_u64;
    for entry in fs::read_dir(dir).map_err(|_| "LOG")? {
        let path = entry.map_err(|_| "LOG")?.path();
        if !managed(&path) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|_| "LOG")?;
        if !meta.is_file() || !regular(&meta) {
            continue;
        }
        let modified = meta.modified().map_err(|_| "LOG")?;
        let fallback = OffsetDateTime::from(modified).unix_timestamp();
        let mut reader = BufReader::new(File::open(&path).map_err(|_| "LOG")?);
        loop {
            let mut line = Vec::new();
            let count = reader
                .by_ref()
                .take(limit as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|_| "LOG")?;
            if count == 0 {
                break;
            }
            if line.iter().all(u8::is_ascii_whitespace) && count <= limit {
                continue;
            }
            if count > limit {
                if line.last() != Some(&b'\n') {
                    reader.skip_until(b'\n').map_err(|_| "LOG")?;
                }
                continue;
            }
            let stamp = serde_json::from_slice::<Value>(&line)
                .ok()
                .and_then(|v| epoch(v["atUtc"].as_str()?).ok())
                .unwrap_or(fallback);
            if stamp < cutoff {
                continue;
            }
            total += count;
            newest.push(Reverse((stamp, seq, files.len(), line)));
            seq += 1;
            while total > limit {
                // Older, shorter rows must not fill a gap left by a newer eviction.
                let Reverse((removed, _, _, old)) = newest.pop().unwrap();
                cutoff = removed;
                total -= old.len();
            }
        }
        files.push((path, meta.len(), modified, Vec::new()));
    }
    // Preserve original line order, encoding and line endings in each file.
    let mut kept = newest.into_vec();
    kept.sort_unstable_by_key(|Reverse((_, seq, _, _))| *seq);
    for Reverse((_, _, index, line)) in kept {
        files[index].3.extend_from_slice(&line);
    }
    for (path, size, modified, data) in files {
        if data.len() as u64 == size {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|_| "LOG")?;
        check(
            regular(&meta) && meta.len() == size && meta.modified().ok() == Some(modified),
            "BUSY",
        )?;
        if data.is_empty() {
            fs::remove_file(path).map_err(|_| "WRITE")?;
        } else {
            atomic(&path, &data)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const NOW: i64 = 1_800_000_000;
    fn row(t: i64) -> String {
        format!("{{\"atUtc\":\"{}\",\"event\":\"테스트\"}}\n", utc(t))
    }

    #[test]
    fn expires_records_not_whole_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let file = dir.join("manager.jsonl");
        let first = row(NOW - KEEP_SECONDS);
        let recent = row(NOW - 60);
        let expired = row(NOW - KEEP_SECONDS - 1);
        fs::write(&file, format!("{first}{expired}{recent}")).unwrap();
        let job = dir.join(format!("{}.jsonl", uuid::Uuid::new_v4()));
        fs::write(&job, &expired).unwrap();
        let other = dir.join("unrelated.jsonl");
        fs::write(&other, &expired).unwrap();
        trim(dir, NOW, MAX_BYTES).unwrap();
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            format!("{first}{recent}")
        );
        assert!(!job.exists());
        assert_eq!(fs::read_to_string(other).unwrap(), expired);
    }

    #[test]
    fn global_limit_keeps_complete_newest_rows() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let a = dir.join("manager.jsonl");
        let b = dir.join(NATIVE);
        fs::write(&a, row(NOW - 1) + &row(NOW - 3)).unwrap();
        fs::write(&b, row(NOW - 2) + &row(NOW)).unwrap();
        trim(dir, NOW, row(NOW).len() * 2).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), row(NOW - 1));
        assert_eq!(fs::read_to_string(&b).unwrap(), row(NOW));
        trim(dir, NOW, row(NOW).len() * 2 - 1).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(b).unwrap(), row(NOW));
    }

    #[test]
    fn smaller_older_rows_do_not_backfill_evictions() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join(NATIVE);
        let newest = row(NOW);
        let older = row(NOW - 1).replace("테스트", "a longer message");
        let oldest = row(NOW - 2);
        fs::write(&log, format!("{older}{newest}{oldest}")).unwrap();
        trim(root.path(), NOW, newest.len() + oldest.len()).unwrap();
        assert_eq!(fs::read_to_string(log).unwrap(), newest);
    }

    #[test]
    fn concurrent_writers_and_oversized_input() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("logs");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(root.path().join("state")).unwrap();
        let file = dir.join(NATIVE);
        fs::write(&file, format!("{}\n", "a".repeat(MAX_BYTES + 10))).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| record(root.path(), "sync", "OK", NOW).unwrap());
            }
        });
        let lines = fs::read_to_string(file).unwrap();
        assert_eq!(lines.lines().count(), 4);
        assert!(lines.len() <= MAX_BYTES);
        for line in lines.lines() {
            assert_eq!(serde_json::from_str::<Value>(line).unwrap()["code"], "OK");
        }
    }
}
