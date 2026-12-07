use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ardia_ui::host::{OfficialPlugin, OfficialPluginState};
use ardia_ui::plugins::disclosure::AccessToggle;

use super::grants::GrantBook;
use super::manager::{Manager, ManagerConfig};
use super::official::tests::{Served, approve_v2, archive, entry, saved};
use super::official::{
    FOLDER_TAKEN, Package, install_archive_checked, read_receipts, receipts_path,
};
use super::programs::v3_places;
use super::programs_tests::{Bench, NoBrowser, Quiet, bench};
use crate::plugins::official::{CANCELLED, Download, FetchFailure, Limits};

fn manager_at(bench: &Bench) -> Arc<Manager> {
    let manager = Manager::new(
        ManagerConfig {
            data_dir: bench.data.clone(),
            config_dir: bench.config.clone(),
            isolated: true,
            persist_grants: true,
        },
        Arc::new(NoBrowser),
        Arc::new(Quiet),
    );
    manager.set_program_places(Ok(v3_places(bench.scratch.places.clone())));
    manager
}

fn listed(manager: &Manager, state: OfficialPluginState) -> OfficialPlugin {
    let mut shown = vec![OfficialPlugin {
        name: "cli".into(),
        title: "Command Line".into(),
        blurb: String::new(),
        icon: String::new(),
        state,
        version: None,
        update: None,
        example: None,
    }];
    manager.show_officials(&mut shown);
    shown.remove(0)
}

fn names_in(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[test]
fn a_v2_install_whose_catalog_moves_to_manifest_3_is_offered_and_moved_at_start() {
    let bench = bench();
    let good = archive("1.0.0", "");
    let mut legacy_only = entry(&good, None);
    legacy_only.v3 = false;
    bench.manager.set_official_catalog(vec![legacy_only]);
    approve_v2(&bench);
    assert!(bench.manager.legacy_upgrades_due().is_empty());
    let mut moved = bench.manager.official_catalog();
    for pinned in &mut moved {
        pinned.v3 = true;
    }
    bench.manager.set_official_catalog(moved);
    let shown = listed(&bench.manager, OfficialPluginState::Installed);
    assert_eq!(shown.state, OfficialPluginState::Installed);
    assert_eq!(shown.update.as_deref(), Some("1.0.0"), "Settings offers it");
    assert_eq!(bench.manager.legacy_upgrades_due(), vec!["cli".to_owned()]);
    bench
        .manager
        .set_official_transport(Some(Arc::new(Served(good))));
    bench.manager.start();
    assert!(read_receipts(&bench.data).contains_key("cli"));
    assert!(bench.manager.is_verified_official("cli"));
    assert!(
        bench.manager.is_running("cli"),
        "its v2 approval carried over"
    );
    assert!(bench.manager.legacy_upgrades_due().is_empty());
    assert_eq!(
        listed(&bench.manager, OfficialPluginState::Installed).update,
        None
    );
    bench.manager.shutdown();
}

#[test]
fn a_missing_or_changed_current_copy_shows_as_not_installed_and_delivery_repairs_it() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    bench
        .manager
        .update_official("cli", &Served(good.clone()))
        .unwrap()
        .unwrap();
    let folder = bench.manager.official_root().join("cli");
    let damages: [&dyn Fn(); 2] = [&|| std::fs::remove_dir_all(&folder).unwrap(), &|| {
        std::fs::write(folder.join("bin/ardia"), "#!/bin/sh\necho changed\n").unwrap()
    }];
    for damage in damages {
        assert_eq!(
            listed(&bench.manager, OfficialPluginState::Available).state,
            OfficialPluginState::Installed
        );
        damage();
        assert_eq!(
            listed(&bench.manager, OfficialPluginState::Installed).state,
            OfficialPluginState::Available,
            "a damaged copy offers Install again"
        );
        let repaired = bench
            .manager
            .update_official("cli", &Served(good.clone()))
            .unwrap();
        assert!(repaired.is_some(), "the same version installs again");
        assert!(bench.manager.is_verified_official("cli"));
        assert_eq!(names_in(&bench.manager.official_root()), vec!["cli"]);
    }
}

#[test]
fn a_folder_made_at_the_target_while_unpacking_is_left_alone() {
    let bench = bench();
    let good = archive("1.0.0", "");
    let pinned = entry(&good, None);
    let root = bench.manager.official_root();
    let package = Package {
        data_dir: &bench.data,
        root: &root,
        entry: &pinned,
        limits: Limits::default(),
        cancel: Arc::default(),
    };
    let mine = root.join("cli");
    let refused = install_archive_checked(&package, &saved(&bench, &good), &|_| {
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("notes.txt"), "mine").unwrap();
    })
    .unwrap_err();
    assert_eq!(refused, FOLDER_TAKEN);
    assert_eq!(names_in(&mine), vec!["notes.txt"]);
    assert_eq!(
        std::fs::read_to_string(mine.join("notes.txt")).unwrap(),
        "mine"
    );
    assert!(read_receipts(&bench.data).is_empty());
    assert_eq!(names_in(&root), vec!["cli"]);
}

fn installed_and_on(bench: &Bench) -> (Arc<Manager>, PathBuf) {
    let manager = manager_at(bench);
    let good = archive("1.0.0", "");
    manager.set_official_catalog(vec![entry(&good, None)]);
    manager
        .install_official_archive("cli", &saved(bench, &good))
        .unwrap();
    manager
        .set_grant("cli", AccessToggle::Enabled, true)
        .unwrap();
    manager.enable("cli").unwrap();
    let root = manager.official_root();
    (manager, root)
}

fn still_installed(bench: &Bench, manager: &Manager, root: &Path) {
    assert!(root.join("cli/plugin.json").is_file());
    assert_eq!(names_in(root), vec!["cli"], "nothing parked is left over");
    assert!(read_receipts(&bench.data).contains_key("cli"));
    assert!(
        GrantBook::load(&bench.data)
            .get("cli")
            .is_some_and(|grants| grants.enabled)
    );
    assert!(manager.is_verified_official("cli"));
    assert!(manager.is_running("cli"), "it's back on");
}

#[test]
fn an_uninstall_whose_grant_or_receipt_cant_be_saved_keeps_everything_for_a_retry() {
    let bench = bench();
    let (manager, root) = installed_and_on(&bench);
    let grant_blocker = bench.data.join("PluginsV3/grants.json.tmp");
    std::fs::create_dir_all(&grant_blocker).unwrap();
    assert!(manager.uninstall_official("cli").is_err());
    still_installed(&bench, &manager, &root);
    std::fs::remove_dir(&grant_blocker).unwrap();
    let receipt_blocker =
        receipts_path(&bench.data).with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::create_dir_all(&receipt_blocker).unwrap();
    assert!(manager.uninstall_official("cli").is_err());
    still_installed(&bench, &manager, &root);
    std::fs::remove_dir(&receipt_blocker).unwrap();
    manager.uninstall_official("cli").unwrap();
    assert!(!root.join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
    assert!(GrantBook::load(&bench.data).get("cli").is_none());
    manager.shutdown();
}

struct SkippedMidway {
    manager: Arc<Manager>,
    bytes: Vec<u8>,
    asked: AtomicBool,
}

impl Download for SkippedMidway {
    fn download(
        &self,
        _url: &str,
        to: &Path,
        cancel: &Arc<AtomicBool>,
        _progress: &mut dyn FnMut(u64, u64),
        _limits: &Limits,
    ) -> Result<(), FetchFailure> {
        self.asked.store(
            self.manager.cancel_official_install("cli"),
            Ordering::Release,
        );
        assert!(cancel.load(Ordering::Acquire), "the transport sees it too");
        std::fs::write(to, &self.bytes).unwrap();
        Ok(())
    }
}

#[test]
fn skipping_an_install_in_flight_commits_nothing() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    let skipped = SkippedMidway {
        manager: Arc::clone(&bench.manager),
        bytes: good.clone(),
        asked: AtomicBool::new(false),
    };
    assert_eq!(
        bench.manager.deliver_official("cli", &skipped),
        Err(CANCELLED.to_owned())
    );
    assert!(skipped.asked.load(Ordering::Acquire));
    let root = bench.manager.official_root();
    assert!(!root.join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
    assert!(!bench.manager.installing_official("cli"));
    assert!(!bench.manager.cancel_official_install("cli"));
    let package = Package {
        data_dir: &bench.data,
        root: &root,
        entry: &entry(&good, None),
        limits: Limits::default(),
        cancel: Arc::default(),
    };
    let unpacking = install_archive_checked(&package, &saved(&bench, &good), &|_| {
        package.cancel.store(true, Ordering::Release);
    });
    assert_eq!(unpacking.unwrap_err(), CANCELLED);
    assert!(!root.join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
    bench
        .manager
        .deliver_official("cli", &Served(good))
        .unwrap();
    assert!(bench.manager.is_verified_official("cli"));
}
