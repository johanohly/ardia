use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::super::migrate::Migration;
use super::super::programs_tests::{Bench, bench, launcher};
use super::*;
use crate::plugins::folders::OFFICIAL_FOLDER;
use crate::plugins::folders::PinEntry;
use crate::plugins::legacy_install::{KNOWN_ROOTS, LegacySpec};
use crate::plugins::official::tests::{Entry, file, gz, pin_entry, sha, tar};
use crate::plugins::official::{FetchFailure, Limits, Store, folder_id, verify_and_publish};
use crate::plugins::records::approval_hash;

pub fn cli_manifest(version: &str, extra_caps: &str) -> String {
    format!(
        r#"{{"manifest":3,"id":"cli","name":"Command Line","version":"{version}","official":true,"capabilities":{{"programs":true{extra_caps}}},"contributes":{{"programs":[{{"name":"ardia","path":"bin/ardia","claim":true}}]}}}}"#
    )
}

pub fn archive(version: &str, extra_caps: &str) -> Vec<u8> {
    let text = cli_manifest(version, extra_caps);
    gz(&tar(&[
        Entry {
            path: "cli/",
            body: b"",
            mode: 0o755,
            kind: b'5',
        },
        Entry {
            path: "cli/bin/",
            body: b"",
            mode: 0o755,
            kind: b'5',
        },
        file("cli/plugin.json", text.as_bytes()),
        Entry {
            path: "cli/bin/ardia",
            body: b"#!/bin/sh\necho new\n",
            mode: 0o755,
            kind: b'0',
        },
    ]))
}

pub fn entry(bytes: &[u8], legacy: Option<LegacySpec>) -> PinEntry {
    PinEntry {
        name: "cli".into(),
        title: "Command Line".into(),
        icon: "terminal.fill".into(),
        version: "1.0.0".into(),
        sha256: sha(bytes),
        trusted: Vec::new(),
        preselected: true,
        blurb: "Drive Ardia from your terminal.".into(),
        file: Some("cli.tar.gz".into()),
        url: Some("https://example.invalid/cli.tar.gz".into()),
        reserved_programs: vec!["ardia".into()],
        example: None,
        legacy_install: legacy,
        v3: true,
    }
}

pub fn saved(bench: &Bench, bytes: &[u8]) -> PathBuf {
    let path = bench
        .scratch
        .root
        .join(format!("cli-{}.tar.gz", sha(bytes)));
    std::fs::write(&path, bytes).unwrap();
    path
}

pub struct Served(pub Vec<u8>);

impl Download for Served {
    fn download(
        &self,
        _url: &str,
        to: &Path,
        _cancel: &Arc<AtomicBool>,
        _progress: &mut dyn FnMut(u64, u64),
        _limits: &Limits,
    ) -> Result<(), FetchFailure> {
        std::fs::write(to, &self.0).unwrap();
        Ok(())
    }
}

pub fn record_v2(data: &Path, approved: &str) {
    let record = serde_json::json!({
        "version": 1,
        "plugins": { "cli": { "enabled": true, "approved": approved } }
    });
    std::fs::write(data.join("plugins.json"), record.to_string()).unwrap();
}

pub fn install_v2(bench: &Bench) -> String {
    let text = r#"{"manifest":2,"name":"cli","version":"1.0.0","official":true,"contributes":{"programs":[{"name":"ardia"}]}}"#;
    let bytes = gz(&tar(&[
        Entry {
            path: "cli/",
            body: b"",
            mode: 0o755,
            kind: b'5',
        },
        file("cli/plugin.json", text.as_bytes()),
    ]));
    let legacy = pin_entry("cli", &bytes);
    let archive = bench.scratch.root.join("cli-v2.tar.gz");
    std::fs::write(&archive, &bytes).unwrap();
    let store = Store::new(bench.data.join(OFFICIAL_FOLDER));
    let scratch = store.make_scratch("cli", ".fetch-").unwrap();
    verify_and_publish(
        &legacy,
        std::slice::from_ref(&legacy),
        &archive,
        &scratch,
        &store,
    )
    .unwrap();
    assert!(store.activate("cli", &legacy.sha256));
    let mut catalog = bench.manager.official_catalog();
    for pinned in catalog.iter_mut().filter(|pinned| pinned.name == "cli") {
        pinned.trusted.push(legacy.sha256.clone());
    }
    bench.manager.set_official_catalog(catalog);
    approval_hash(text, &folder_id(&legacy.sha256))
}

pub fn approve_v2(bench: &Bench) {
    let approved = install_v2(bench);
    record_v2(&bench.data, &approved);
}

#[test]
fn a_matching_archive_installs_and_a_mismatched_one_never_touches_the_plugins_folder() {
    let bench = bench();
    let good = archive("1.0.0", "");
    let other = archive("9.9.9", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    let wrong = bench
        .manager
        .install_official_archive("cli", &saved(&bench, &other))
        .unwrap_err();
    assert!(wrong.contains("doesn't match"), "{wrong}");
    let root = bench.manager.official_root();
    assert!(!root.exists(), "nothing was written before the check");
    assert!(read_receipts(&bench.data).is_empty());
    let installed = bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap();
    assert_eq!(installed.version, "1.0.0");
    assert_eq!(installed.previous, None);
    assert_eq!(installed.folder, root.join("cli"));
    assert!(root.join("cli/bin/ardia").is_file());
    let leftovers: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    assert_eq!(leftovers, vec!["cli"]);
    assert_eq!(read_receipts(&bench.data)["cli"].sha256, sha(&good));
    assert!(bench.manager.is_verified_official("cli"));
    std::fs::write(root.join("cli/bin/ardia"), "#!/bin/sh\necho tampered\n").unwrap();
    assert!(
        !bench.manager.is_verified_official("cli"),
        "a changed copy isn't trusted"
    );
    assert!(bench.manager.uninstall_official("cli").is_ok());
    assert!(!root.join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
}

#[test]
fn a_users_own_folder_by_that_name_is_left_alone() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    let mine = bench.manager.official_root().join("cli");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::write(mine.join("notes.txt"), "mine").unwrap();
    let refused = bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap_err();
    assert_eq!(refused, FOLDER_TAKEN);
    assert_eq!(
        std::fs::read_to_string(mine.join("notes.txt")).unwrap(),
        "mine"
    );
    let unknown = bench
        .manager
        .install_official_archive("nope", &mine)
        .unwrap_err();
    assert_eq!(unknown, NOT_IN_CATALOG);
}

#[test]
fn a_first_install_never_replaces_a_folder_that_appeared_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let stage = dir.path().join(".cli.staging");
    let target = dir.path().join("cli");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join("plugin.json"), "{}").unwrap();
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("notes.txt"), "mine").unwrap();
    assert_eq!(place_first(&stage, &target), Err(FOLDER_TAKEN.to_owned()));
    assert_eq!(
        std::fs::read_to_string(target.join("notes.txt")).unwrap(),
        "mine"
    );
    assert!(stage.join("plugin.json").is_file());
    std::fs::remove_dir_all(&target).unwrap();
    assert_eq!(place_first(&stage, &target), Ok(()));
    assert!(target.join("plugin.json").is_file());
}

#[test]
fn updates_download_only_when_the_catalog_moves_and_verify_every_time() {
    let bench = bench();
    let first = archive("1.0.0", "");
    bench
        .manager
        .set_official_catalog(vec![entry(&first, None)]);
    let installed = bench
        .manager
        .update_official("cli", &Served(first.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(installed.version, "1.0.0");
    assert_eq!(
        bench
            .manager
            .update_official("cli", &Served(first))
            .unwrap(),
        None
    );
    let second = archive("1.1.0", "");
    bench
        .manager
        .set_official_catalog(vec![entry(&second, None)]);
    let tampered = bench
        .manager
        .update_official("cli", &Served(archive("6.6.6", "")))
        .unwrap_err();
    assert!(tampered.contains("doesn't match"), "{tampered}");
    let updated = bench
        .manager
        .update_official("cli", &Served(second))
        .unwrap()
        .unwrap();
    assert_eq!(updated.version, "1.1.0");
    assert_eq!(updated.previous.as_deref(), Some("1.0.0"));
    assert!(bench.manager.is_verified_official("cli"));
}

#[test]
fn a_v2_approval_carries_over_once_and_only_to_a_verified_official_copy() {
    let bench = bench();
    let good = archive("1.0.0", r#","process":true"#);
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap();
    assert!(
        !bench.manager.is_running("cli"),
        "never on before a decision"
    );
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::NotApproved
    );
    approve_v2(&bench);
    let folder = bench.manager.official_root().join("cli/bin/ardia");
    let kept = std::fs::read(&folder).unwrap();
    std::fs::write(&folder, "#!/bin/sh\necho swapped\n").unwrap();
    assert!(matches!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::NeedsReview(_)
    ));
    std::fs::write(&folder, &kept).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::Migrated
    );
    let ctx = bench
        .manager
        .running("cli")
        .expect("running after migration");
    assert!(ctx.effective.enabled);
    assert!(
        !ctx.effective.subprocesses,
        "opt-in access still needs the user"
    );
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_ok());
    assert_eq!(
        bench.manager.program_status("cli").unwrap()["state"],
        "linked"
    );
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::Already
    );
    bench.manager.disable("cli");
    bench
        .manager
        .set_grant(
            "cli",
            ardia_ui::plugins::disclosure::AccessToggle::Enabled,
            false,
        )
        .unwrap();
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::TurnedOff
    );
}

#[test]
fn v2_approval_never_silently_grants_new_v3_capabilities() {
    for extra in [r#","net":["https://api.example.com"]"#, r#","chrome":true"#] {
        let bench = bench();
        let expanded = archive("1.0.0", extra);
        bench
            .manager
            .set_official_catalog(vec![entry(&expanded, None)]);
        bench
            .manager
            .install_official_archive("cli", &saved(&bench, &expanded))
            .unwrap();
        approve_v2(&bench);
        assert!(
            matches!(
                bench.manager.migrate_official_v2("cli").unwrap(),
                Migration::NeedsReview(_)
            ),
            "expected review for {extra}"
        );
        assert!(!bench.manager.is_running("cli"));
    }
}

#[test]
fn the_old_shell_install_is_adopted_into_the_v3_copy() {
    let bench = bench();
    let home = bench.scratch.root.join("cli-home");
    let old_bin = home.join("0.6.0").join("bin");
    std::fs::create_dir_all(&old_bin).unwrap();
    std::fs::write(old_bin.join("ardia"), "#!/bin/sh\necho old\n").unwrap();
    std::fs::set_permissions(
        old_bin.join("ardia"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("0.6.0", home.join("current")).unwrap();
    std::fs::create_dir_all(&bench.scratch.places.bin_dir).unwrap();
    symlink(
        home.join("current").join("bin").join("ardia"),
        launcher(&bench.scratch, "ardia"),
    )
    .unwrap();
    let spec = LegacySpec {
        program: "ardia".into(),
        root: KNOWN_ROOTS[0].into(),
        current: "current".into(),
    };
    let good = archive("1.0.0", "");
    bench
        .manager
        .set_official_catalog(vec![entry(&good, Some(spec))]);
    bench
        .manager
        .programs()
        .set_legacy_home(Some(home.display().to_string()));
    bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap();
    approve_v2(&bench);
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::Migrated
    );
    let managed = bench.scratch.root.join("ProgramsV3/cli/current");
    assert_eq!(std::fs::read_link(home.join("current")).unwrap(), managed);
    let now = std::fs::read_link(launcher(&bench.scratch, "ardia")).unwrap();
    assert!(
        now.starts_with(bench.scratch.root.join("ProgramsV3/cli")),
        "{now:?}"
    );
}

#[test]
fn an_update_whose_receipt_cant_be_written_puts_the_earlier_copy_back() {
    let bench = bench();
    let first = archive("1.0.0", "");
    bench
        .manager
        .set_official_catalog(vec![entry(&first, None)]);
    bench
        .manager
        .install_official_archive("cli", &saved(&bench, &first))
        .unwrap();
    let second = archive("1.1.0", "");
    bench
        .manager
        .set_official_catalog(vec![entry(&second, None)]);
    let blocker =
        receipts_path(&bench.data).with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::create_dir_all(&blocker).unwrap();
    let failed = bench
        .manager
        .install_official_archive("cli", &saved(&bench, &second))
        .unwrap_err();
    assert!(failed.contains("couldn't record"), "{failed}");
    let root = bench.manager.official_root();
    let kept = std::fs::read_to_string(root.join("cli/plugin.json")).unwrap();
    assert!(kept.contains(r#""version":"1.0.0""#), "{kept}");
    assert_eq!(read_receipts(&bench.data)["cli"].version, "1.0.0");
    let leftovers: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    assert_eq!(leftovers, vec!["cli"]);
}
