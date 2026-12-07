use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ardia_ui::host::{OfficialPlugin, OfficialPluginState};

use super::manager::Manager;
use super::official::read_receipts;
use super::official::tests::{Served, approve_v2, archive, entry};
use super::programs_tests::bench;
use crate::plugins::official::{CANCELLED, Download, FetchFailure, Limits};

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
    bench
        .manager
        .deliver_official("cli", &Served(good))
        .unwrap();
    assert!(bench.manager.is_verified_official("cli"));
}

struct SupersededMidway {
    manager: Arc<Manager>,
    bytes: Vec<u8>,
}

impl Download for SupersededMidway {
    fn download(
        &self,
        _url: &str,
        to: &Path,
        cancel: &Arc<AtomicBool>,
        _progress: &mut dyn FnMut(u64, u64),
        _limits: &Limits,
    ) -> Result<(), FetchFailure> {
        let newer = to.with_file_name("newer.tar.gz");
        std::fs::write(&newer, &self.bytes).unwrap();
        self.manager
            .install_official_archive("cli", &newer)
            .unwrap();
        assert!(
            cancel.load(Ordering::Acquire),
            "the newer install cancelled this one"
        );
        std::fs::write(to, &self.bytes).unwrap();
        Ok(())
    }
}

#[test]
fn a_newer_install_of_the_same_plugin_cancels_the_earlier_one() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    let superseded = SupersededMidway {
        manager: Arc::clone(&bench.manager),
        bytes: good,
    };
    assert_eq!(
        bench.manager.install_official("cli", &superseded),
        Err(CANCELLED.to_owned())
    );
    assert!(bench.manager.is_verified_official("cli"));
    assert!(!bench.manager.installing_official("cli"));
}
