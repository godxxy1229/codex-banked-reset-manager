use super::*;

fn sandbox(test: impl FnOnce(&Path)) {
    let dir = tempfile::tempdir().unwrap();
    let old = TEST_ROOT.with_borrow_mut(|root| root.replace(dir.path().to_owned()));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(dir.path())));
    TEST_ROOT.with_borrow_mut(|root| *root = old);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic)
    }
}

fn runner(content: &str) -> String {
    let sha = digest(content.as_bytes());
    fs::write(model::runtime(&sha).unwrap(), content).unwrap();
    sha
}

fn setup(root: &Path) -> String {
    for d in ["state", "runners", "backups", "manifests"] {
        fs::create_dir(root.join(d)).unwrap();
    }
    for name in ["current", "previous"] {
        let path = root.join(format!("backups/runner-{name}.exe"));
        fs::write(path.with_extension("exe.sha256"), runner(name)).unwrap();
        fs::write(path, name).unwrap();
    }
    save(
        &model::policy().unwrap(),
        &json!({
            "schemaVersion":2, "nativeSha256":digest(b"current"), "enabled":false,
            "blocked":null, "currentJob":null, "quarantine":[],
            "accountEmailSha256":"a".repeat(64)
        }),
    )
    .unwrap();
    runner("orphan")
}

#[test]
fn empty_profile_does_not_create_a_directory_or_call_com() {
    sandbox(|root| {
        let before = inventory(RELEASES, |_| panic!()).unwrap();
        assert_eq!(before["reclaimableBytes"], 0);
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    });
}

#[test]
fn only_unreferenced_known_images_enter_the_estimate() {
    sandbox(|root| {
        let orphan = setup(root);
        let old = runner("old");
        let task = runner("disabled");
        let process = runner("process");
        let archive = runner("archive");
        let current = digest(b"current");
        let previous = digest(b"previous");
        let unknown = runner("unknown");
        let known = [
            orphan.as_str(),
            &old,
            &task,
            &process,
            &archive,
            &current,
            &previous,
        ];
        let copy = root.join("backups/record");
        fs::create_dir(&copy).unwrap();
        save(
            &copy.join("snapshot.json"),
            &json!({"format":3,"targetNativeSha256":archive}),
        )
        .unwrap();
        let job = root.join("manifests/test.json");
        save(
            &job,
            &json!({"schemaVersion":4,"state":"INDETERMINATE","nativeSha256":old}),
        )
        .unwrap();
        let report = inventory(&known, |files| {
            exclude(
                files,
                &format!("<Command>CodexResetManager-{task}.exe</Command>"),
            );
            exclude(
                files,
                &format!("CodexResetManager-{process}.exe").to_uppercase(),
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(report["runnerFiles"], 8);
        assert_eq!(report["reclaimableBytes"], 6);
        for sha in [
            &orphan, &unknown, &archive, &task, &process, &previous, &current, &old,
        ] {
            assert_eq!(&hash(&model::runtime(sha).unwrap()).unwrap(), sha);
            assert!(!report.to_string().contains(sha));
        }
        assert!(job.exists() && copy.join("snapshot.json").exists());
    });
}

#[test]
fn unreadable_or_changing_evidence_never_produces_an_estimate() {
    sandbox(|root| {
        let orphan = setup(root);
        let report = |live: fn(&mut Candidates) -> R<()>| inventory(&[&orphan], live).unwrap();
        assert!(report(|_| Err("SCHEDULER"))["reclaimableBytes"].is_null());
        let marker = model::marker().unwrap();
        fs::write(&marker, b"{}").unwrap();
        assert_eq!(report(|_| panic!())["unavailableReason"], "MIGRATION");
        fs::remove_file(&marker).unwrap();
        assert!(report(|_| save(&model::marker()?, &json!({})))["reclaimableBytes"].is_null());
        fs::remove_file(marker).unwrap();
        fs::write(root.join("manifests/test.json"), b"{").unwrap();
        assert!(report(|_| panic!())["reclaimableBytes"].is_null());
    });
}

#[test]
fn unknown_corrupt_or_hardlinked_files_are_never_candidates() {
    sandbox(|root| {
        let orphan = setup(root);
        let check = || inventory(&[&orphan], |_| panic!()).unwrap();
        let path = model::runtime(&orphan).unwrap();
        let link = root.join("outside");
        fs::hard_link(&path, &link).unwrap();
        assert_eq!(check()["reclaimableBytes"], 0);
        fs::remove_file(link).unwrap();
        fs::write(path, b"different").unwrap();
        assert_eq!(check()["reclaimableBytes"], 0);
    });
}
