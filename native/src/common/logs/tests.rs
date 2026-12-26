use super::*;

const NOW: i64 = 1_800_000_000;

fn trim(dir: &Path, at: i64, limit: usize) -> R<()> {
    maintain(dir, at, limit, &[])
}

fn row(t: i64) -> String {
    format!("{{\"atUtc\":\"{}\",\"event\":\"테스트\"}}\n", utc(t))
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("logs");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(base.path().join("state")).unwrap();
    (base, dir)
}

#[test]
fn locked_manager_does_not_suspend_retention_and_rejoins_on_unlock() {
    let (base, dir) = fixture();
    let native = dir.join(NATIVE);
    let manager = dir.join("manager.jsonl");
    let job = dir.join(format!("{}.jsonl", uuid::Uuid::new_v4()));
    let expired = row(NOW - KEEP_SECONDS - 1);
    let fresh = row(NOW - 1);
    let large = row(NOW - 2).replace("테스트", &"x".repeat(MAX_BYTES / 2 - 200));
    fs::write(&native, format!("{expired}{large}{large}")).unwrap();
    fs::write(&job, format!("{fresh}{expired}")).unwrap();
    let legacy = row(NOW + 1).replace("테스트", &"y".repeat(MAX_BYTES - 200));
    let latest = row(NOW + 30);
    fs::write(&manager, format!("{expired}{legacy}{latest}")).unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&manager)
        .unwrap();
    for i in 0..12 {
        let _ = record(base.path(), "sync", "OK", NOW + i);
        let bytes = fs::metadata(&native).unwrap().len() + fs::metadata(&job).unwrap().len();
        assert!(bytes <= MAX_BYTES as u64);
        assert_eq!(fs::read_to_string(&job).unwrap(), fresh);
    }
    let kept = fs::read_to_string(&native).unwrap();
    assert_eq!(kept.matches("\"code\":\"OK\"").count(), 12);
    assert!(kept.starts_with(&large));
    assert!(!kept.contains(&expired));
    drop(held);
    assert!(fs::read_to_string(&manager).unwrap() == format!("{expired}{legacy}{latest}"));
    record(base.path(), "pause", "OK", NOW + 12).unwrap();
    assert!(!job.exists());
    assert_eq!(fs::read_to_string(&manager).unwrap(), latest);
    let kept = fs::read_to_string(&native).unwrap();
    assert!(kept.len() + latest.len() <= MAX_BYTES);
    assert!(kept.contains("\"event\":\"pause\""));
    assert!(!kept.contains(&large));
}

#[test]
fn replacement_and_delete_denied_do_not_block_other_files() {
    let (base, dir) = fixture();
    let native = dir.join(NATIVE);
    let manager = dir.join("manager.jsonl");
    let job = dir.join(format!("{}.jsonl", uuid::Uuid::new_v4()));
    let expired = row(NOW - KEEP_SECONDS - 1);
    let fresh = row(NOW);
    fs::write(&native, &expired).unwrap();
    fs::write(&manager, format!("{expired}{fresh}")).unwrap();
    fs::write(&job, &expired).unwrap();
    let readers = [hold(&manager, false), hold(&job, false)];
    let _ = record(base.path(), "guard", "OK", NOW);
    assert_eq!(
        fs::read_to_string(&manager).unwrap(),
        format!("{expired}{fresh}")
    );
    assert_eq!(fs::read_to_string(&job).unwrap(), expired);
    let kept = fs::read_to_string(&native).unwrap();
    assert_eq!(kept.lines().count(), 1);
    assert!(kept.contains("\"event\":\"guard\""));
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    drop(readers);
    record(base.path(), "guard", "OK", NOW + 1).unwrap();
    assert_eq!(fs::read_to_string(&manager).unwrap(), fresh);
    assert!(!job.exists());
}

#[test]
fn append_only_viewer_still_allows_complete_events_up_to_the_limit() {
    let (_base, dir) = fixture();
    let file = dir.join(NATIVE);
    let event = row(NOW);
    let limit = event.len() * 2;
    fs::write(&file, &event).unwrap();
    let reader = hold(&file, false);
    for _ in 0..2 {
        let _ = maintain(&dir, NOW, limit, event.as_bytes());
        assert_eq!(fs::read_to_string(&file).unwrap(), event.repeat(2));
    }
    drop(reader);
    let next = row(NOW + 1);
    maintain(&dir, NOW + 1, limit, next.as_bytes()).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), event + &next);
}

#[test]
fn unreadable_native_is_left_intact_while_legacy_expires() {
    let (base, dir) = fixture();
    let native = dir.join(NATIVE);
    let manager = dir.join("manager.jsonl");
    let expired = row(NOW - KEEP_SECONDS - 1);
    fs::write(&native, &expired).unwrap();
    fs::write(&manager, &expired).unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&native)
        .unwrap();
    assert!(record(base.path(), "sync", "OK", NOW).is_err());
    assert!(!manager.exists());
    drop(held);
    assert_eq!(fs::read_to_string(&native).unwrap(), expired);
}

#[test]
fn unterminated_tail_cannot_swallow_a_new_event() {
    let (base, dir) = fixture();
    let file = dir.join(NATIVE);
    let first = row(NOW - 1).replace('\n', "\r\n");
    let tail = row(NOW - KEEP_SECONDS - 1);
    fs::write(&file, format!("{first}{}", tail.trim_end())).unwrap();
    record(base.path(), "sync", "OK", NOW).unwrap();
    let data = fs::read_to_string(&file).unwrap();
    let last = data.strip_prefix(&first).unwrap();
    assert_eq!(serde_json::from_str::<Value>(last).unwrap()["code"], "OK");
}

#[test]
fn mid_read_failure_cannot_evict_rows_from_another_file() {
    let (base, dir) = fixture();
    let manager = dir.join("manager.jsonl");
    let native = dir.join(NATIVE);
    let newer = row(NOW).repeat(900);
    let older = row(NOW - 1);
    fs::write(&manager, &newer).unwrap();
    fs::write(&native, format!("{}{}", row(NOW - KEEP_SECONDS - 1), older)).unwrap();
    // The handle shares reads and deletion, but a later buffer overlaps
    // a byte-range lock. None of the preceding rows can count.
    let held = File::open(&manager).unwrap();
    let mut ov: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = 32_768;
    assert_ne!(
        unsafe {
            LockFileEx(
                held.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut ov,
            )
        },
        0
    );
    let mut source = Source::open(manager.clone(), &[]).unwrap();
    let mut seen = 0;
    assert!(
        source
            .scan(NOW, older.len(), |_, _| {
                seen += 1;
                Ok(())
            })
            .is_err()
    );
    assert!(seen > 0);
    drop(source);
    assert!(trim(&dir, NOW, older.len()).is_err());
    assert_eq!(fs::read_to_string(&native).unwrap(), older);
    drop(held);
    assert_eq!(fs::read_to_string(&manager).unwrap(), newer);
    record(base.path(), "sync", "OK", NOW).unwrap();
}

#[test]
fn corrupt_rows_use_file_time_and_valid_rows_keep_their_bytes() {
    let (_base, dir) = fixture();
    let manager = dir.join("manager.jsonl");
    let native = dir.join(NATIVE);
    let fresh = row(NOW).replace('\n', "\r\n");
    let mut data = b"\xff\xfe\n".to_vec();
    data.extend_from_slice(fresh.as_bytes());
    for (file, age) in [(&native, KEEP_SECONDS), (&manager, KEEP_SECONDS + 1)] {
        fs::write(file, &data).unwrap();
        File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs((NOW - age) as u64))
            .unwrap();
    }
    trim(&dir, NOW, MAX_BYTES).unwrap();
    assert_eq!(fs::read(native).unwrap(), data);
    assert_eq!(fs::read(manager).unwrap(), fresh.as_bytes());
}

#[test]
fn tied_timestamps_drop_whole_rows_in_original_order() {
    let (_base, dir) = fixture();
    let file = dir.join(NATIVE);
    let short = row(NOW).replace("테스트", "a");
    let long = row(NOW).replace("테스트", "not enough space");
    let last = row(NOW);
    fs::write(&file, format!("{short}{long}{last}")).unwrap();
    trim(&dir, NOW, short.len() + last.len()).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), last);
}

#[test]
fn linked_files_are_never_appended_or_pruned() {
    let (base, dir) = fixture();
    let original = base.path().join("unrelated");
    let expired = row(NOW - KEEP_SECONDS - 1);
    fs::write(&original, &expired).unwrap();
    let native = dir.join(NATIVE);
    fs::hard_link(&original, &native).unwrap();
    assert!(record(base.path(), "pause", "OK", NOW).is_err());
    assert_eq!(fs::read_to_string(&original).unwrap(), expired);
    assert_eq!(fs::read_to_string(&native).unwrap(), expired);
}

#[test]
fn fast_timestamp_path_defers_unexpected_json_to_the_parser() {
    let (_base, dir) = fixture();
    let file = dir.join(NATIVE);
    let old = utc(NOW - KEEP_SECONDS - 1);
    let fresh = utc(NOW);
    let plain = format!("{{\"atUtc\":\"{old}\",\"code\":\"OK\",\"event\":\"sync\"}}\n");
    let escaped = plain.replace("sync", r#"a\"b"#);
    let duplicate = plain.replace("\"code\"", &format!("\"atUtc\":\"{fresh}\",\"code\""));
    let invalid = plain.replace("sync", "x\"y");
    fs::write(&file, format!("{plain}{duplicate}{escaped}{invalid}")).unwrap();
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(NOW as u64))
        .unwrap();
    trim(&dir, NOW, MAX_BYTES).unwrap();
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        format!("{duplicate}{invalid}")
    );
}

#[test]
fn replacement_with_the_same_length_and_mtime_is_not_overwritten() {
    let (base, dir) = fixture();
    let file = dir.join("manager.jsonl");
    let original = row(NOW - KEEP_SECONDS - 1) + &row(NOW);
    let other = original.replace("테스트", "new value");
    assert_eq!(original.len(), other.len());
    fs::write(&file, &original).unwrap();
    let time = fs::metadata(&file).unwrap().modified().unwrap();
    let mut source = Source::open(file.clone(), &[]).unwrap();
    source.scan(NOW, MAX_BYTES, |_, _| Ok(())).unwrap();
    let update = source.stage(NOW, MAX_BYTES, i64::MIN, &mut 0).unwrap();
    assert!(matches!(update, Update::Replace(_)));
    assert_eq!(fs::read_to_string(&file).unwrap(), original);

    // Simulate another writer in the gap between close and rename.
    source.handle = File::create(base.path().join("stand-in")).unwrap();
    fs::rename(&file, base.path().join("old")).unwrap();
    fs::write(&file, &other).unwrap();
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert_eq!(source.commit(update), Err("BUSY"));
    assert_eq!(fs::read_to_string(&file).unwrap(), other);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn public_log_ignores_writer_errors_and_never_changes_the_locked_file() {
    let (base, dir) = fixture();
    let file = dir.join(NATIVE);
    fs::write(&file, b"original").unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    let old = TEST_ROOT.with_borrow_mut(|root| root.replace(base.path().to_owned()));
    log("pause", "OK");
    TEST_ROOT.with_borrow_mut(|root| *root = old);
    drop(held);
    assert_eq!(fs::read(&file).unwrap(), b"original");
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
    let (root, dir) = fixture();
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
