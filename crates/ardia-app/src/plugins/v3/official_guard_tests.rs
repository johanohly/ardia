use std::collections::BTreeSet;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ardia_ui::host::{OfficialPlugin, OfficialPluginState};
use ardia_ui::plugins::disclosure::AccessToggle;

use super::grants::GrantBook;
use super::manager::{Manager, ManagerConfig};
use super::manifest::parse;
use super::migrate::{self, Migration};
use super::official::tests::{Served, approve_v2, archive, entry, install_v2, record_v2, saved};
use super::official::{
    CHANGED_WHILE_UNPACKED, NOT_IN_CATALOG, Package, TAMPERED_OFFICIAL, install_archive_checked,
    read_receipts,
};
use super::programs::{LinkState, UNREVIEWED, v3_places};
use super::programs_tests::{
    Bench, NoBrowser, Quiet, bench, enable, launcher, programs_manifest, tool, write_plugin,
};
use crate::plugins::official::Limits;
use crate::plugins::programs::tests::{program_file, write_script};
use crate::plugins::programs::{self, Bin, Places, owned_launchers, remove_still_held};

fn rewritable(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_file_changed_after_unpacking_never_reaches_the_plugins_folder_or_a_receipt() {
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
    let poisoned = install_archive_checked(&package, &saved(&bench, &good), &|stage| {
        std::fs::write(stage.join("bin/ardia"), "#!/bin/sh\necho poisoned\n").unwrap();
    })
    .unwrap_err();
    assert_eq!(poisoned, CHANGED_WHILE_UNPACKED);
    assert!(!root.join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
    install_archive_checked(&package, &saved(&bench, &good), &|_| {}).unwrap();
    assert!(root.join("cli/bin/ardia").is_file());
    assert_eq!(read_receipts(&bench.data)["cli"].version, "1.0.0");
}

#[test]
fn relinking_after_plugin_json_changes_stages_nothing_unreviewed() {
    let bench = bench();
    let dir = bench.data.join("Plugins").join("tool");
    write_plugin(
        &dir,
        &programs_manifest("tool", "1.0.0", &tool("tool"), ""),
        &["tool"],
    );
    enable(&bench.manager, "tool");
    let store = bench.scratch.root.join("ProgramsV3").join("tool");
    let listed = |path: &Path| -> BTreeSet<String> {
        std::fs::read_dir(path)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect()
    };
    let before = listed(&store);
    let grown = format!("{},{}", tool("tool"), tool("extra"));
    write_plugin(
        &dir,
        &programs_manifest("tool", "1.0.0", &grown, ""),
        &["tool", "extra"],
    );
    assert_eq!(
        bench.manager.programs().relink("tool"),
        Ok(LinkState::Failed(UNREVIEWED.into()))
    );
    assert_eq!(listed(&store), before, "nothing new was staged");
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "extra")).is_err());
}

#[test]
fn a_tampered_official_copy_never_starts() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap();
    bench
        .manager
        .set_grant("cli", AccessToggle::Enabled, true)
        .unwrap();
    let runtime = bench.manager.official_root().join("cli/bin/ardia");
    std::fs::write(&runtime, "#!/bin/sh\necho tampered\n").unwrap();
    assert_eq!(
        bench.manager.enable("cli"),
        Err(TAMPERED_OFFICIAL.to_owned())
    );
    assert!(!bench.manager.is_running("cli"));
    approve_v2(&bench);
    bench.manager.disable("cli");
    assert!(matches!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::NeedsReview(_)
    ));
    assert!(!bench.manager.is_running("cli"));
}

#[test]
fn after_update_refuses_a_copied_program_changed_before_it_runs() {
    let bench = bench();
    let linker = bench.manager.programs();
    let dir = bench.config.join("plugins").join("kit");
    let marks = bench.scratch.root.join("marks.txt");
    let text = super::programs_tests::marking_plugin(&dir, "1.0.0", &marks);
    super::programs_tests::trust(&bench, "kit", &dir);
    let request = super::programs::Request {
        id: "kit".into(),
        dir: dir.clone(),
        manifest: parse(&text).unwrap(),
        official: true,
        approved_hash: parse(&text).unwrap().capability_hash(),
    };
    let Some(LinkState::Linked { version, .. }) = linker.link(request.clone()) else {
        panic!("not linked");
    };
    linker.join_after_updates();
    assert_eq!(super::programs_tests::runs(&marks), 1);
    let places = linker.places().unwrap();
    let copy = places.plugin_store("kit").join(&version);
    std::fs::remove_file(copy.join(crate::plugins::after_update::MARKER)).unwrap();
    let program = copy.join("bin").join(program_file("kit"));
    rewritable(&copy.join("bin"));
    rewritable(&program);
    std::fs::write(&program, "#!/bin/sh\necho tampered >> \"$2\"\n").unwrap();
    rewritable(&program);
    let pinned = Arc::new(crate::plugins::official::tree_pinned(&dir).unwrap());
    let generation = linker.current_generation("kit").unwrap();
    let run = linker
        .after_update_run(&request, &places, &version, pinned, generation)
        .expect("a run is due");
    let outcome =
        crate::plugins::after_update::run_steps(crate::plugins::after_update::runs(), &run);
    assert_eq!(outcome, crate::plugins::after_update::Outcome::Failed);
    assert_eq!(
        super::programs_tests::runs(&marks),
        1,
        "the changed copy never ran"
    );
}

#[test]
fn migration_writes_one_grant_with_every_opt_in_off() {
    let text = r#"{"manifest":3,"id":"cli","name":"Command Line","version":"1.0.0","official":true,"main":"main.js","capabilities":{"uiOverrides":true,"process":true}}"#;
    let manifest = parse(text).unwrap();
    let mut book = GrantBook::in_memory();
    assert_eq!(
        migrate::carry_over(&mut book, &manifest, true, true),
        Ok(Migration::Migrated)
    );
    let grants = book.get("cli").unwrap().clone();
    assert!(grants.enabled);
    assert_eq!(grants.approved, manifest.capability_hash());
    assert!(!grants.ui_overrides && !grants.subprocesses && !grants.private_windows);
    assert!(!grants.window_root && !grants.tab_viewport && !grants.webview_origins);
    let data = tempfile::tempdir().unwrap();
    let mut failing = GrantBook::load(data.path());
    let folder = data.path().join(super::grants::GRANTS_FOLDER);
    std::fs::create_dir_all(folder.join("grants.json.tmp")).unwrap();
    assert!(migrate::carry_over(&mut failing, &manifest, true, true).is_err());
    assert!(failing.get("cli").is_none(), "nothing half-written stays");
}

#[test]
fn a_forged_v2_record_never_approves_a_v3_copy() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap();
    record_v2(&bench.data, &"a".repeat(64));
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::NotApproved
    );
    let real = install_v2(&bench);
    record_v2(&bench.data, &"b".repeat(64));
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::NotApproved
    );
    record_v2(&bench.data, &real);
    assert_eq!(
        bench.manager.migrate_official_v2("cli").unwrap(),
        Migration::Migrated
    );
}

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

#[test]
fn startup_withdraws_commands_of_plugins_removed_or_changed_while_closed() {
    let bench = bench();
    let first = manager_at(&bench);
    for id in ["keep", "gone", "grown"] {
        let dir = bench.data.join("Plugins").join(id);
        write_plugin(&dir, &programs_manifest(id, "1.0.0", &tool(id), ""), &[id]);
        enable(&first, id);
        assert!(std::fs::symlink_metadata(launcher(&bench.scratch, id)).is_ok());
    }
    first.shutdown();
    drop(first);
    let gone = bench.data.join("Plugins").join("gone");
    std::fs::remove_dir_all(&gone).unwrap();
    let grown = bench.data.join("Plugins").join("grown");
    let both = format!("{},{}", tool("grown"), tool("more"));
    write_plugin(
        &grown,
        &programs_manifest("grown", "1.0.0", &both, ""),
        &["grown", "more"],
    );
    let second = manager_at(&bench);
    second.start();
    second.shutdown();
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "keep")).is_ok());
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "gone")).is_err());
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "grown")).is_err());
    let store = bench.scratch.root.join("ProgramsV3");
    assert!(
        !store.join("gone").exists(),
        "an uninstalled copy is removed"
    );
}

fn legacy_launcher(places: &Places, plugin: &str, name: &str) -> PathBuf {
    places
        .store
        .join(plugin)
        .join(programs::CURRENT)
        .join("bin")
        .join(program_file(name))
}

#[test]
fn legacy_cleanup_never_removes_a_launcher_v3_took_over() {
    let bench = bench();
    let legacy = bench.scratch.places.clone();
    let current = v3_places(legacy.clone());
    assert_eq!(
        programs::bin_lock_path(&legacy),
        programs::bin_lock_path(&current),
        "both stores share one lock for the PATH folder"
    );
    let held = programs::bin_lock(&legacy).unwrap();
    let other = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(programs::bin_lock_path(&current).unwrap())
        .unwrap();
    assert!(matches!(
        other.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(held);
    let old = legacy_launcher(&legacy, "cli", "ardia");
    let new = legacy_launcher(&current, "cli", "ardia");
    for target in [&old, &new] {
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        write_script(target, "ardia");
    }
    std::fs::create_dir_all(&legacy.bin_dir).unwrap();
    let entry = launcher(&bench.scratch, "ardia");
    symlink(&old, &entry).unwrap();
    let Ok(bin) = Bin::open(&legacy, false) else {
        panic!("the PATH folder didn't open");
    };
    let inspected = owned_launchers("cli", &BTreeSet::new(), &legacy, &bin);
    assert_eq!(inspected.len(), 1);
    std::fs::remove_file(&entry).unwrap();
    symlink(&new, &entry).unwrap();
    remove_still_held(&bin, &inspected);
    assert_eq!(
        std::fs::read_link(&entry).unwrap(),
        new,
        "v3's launcher stays"
    );
    programs::withdraw("cli", &legacy, false);
    assert_eq!(std::fs::read_link(&entry).unwrap(), new);
}

#[test]
fn an_uninstall_whose_folder_stays_keeps_its_receipt_and_grant() {
    let bench = bench();
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    bench
        .manager
        .install_official_archive("cli", &saved(&bench, &good))
        .unwrap();
    bench
        .manager
        .set_grant("cli", AccessToggle::Enabled, true)
        .unwrap();
    let root = bench.manager.official_root();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = bench.manager.uninstall_official("cli");
    rewritable(&root);
    assert!(failed.is_err(), "{failed:?}");
    assert!(root.join("cli").exists());
    assert!(read_receipts(&bench.data).contains_key("cli"));
    assert!(bench.manager.is_verified_official("cli"));
    assert!(bench.manager.uninstall_official("cli").is_ok());
    assert!(!root.join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
}

fn shown(name: &str) -> OfficialPlugin {
    OfficialPlugin {
        name: name.into(),
        title: name.into(),
        blurb: String::new(),
        icon: String::new(),
        state: OfficialPluginState::Available,
        version: None,
        update: None,
        example: None,
    }
}

#[test]
fn the_catalog_dispatch_installs_migrates_and_updates_a_manifest_3_package() {
    let bench = bench();
    let first = archive("1.0.0", "");
    let mut legacy_only = entry(&first, None);
    legacy_only.v3 = false;
    bench.manager.set_official_catalog(vec![legacy_only]);
    assert!(!bench.manager.serves_official("cli"));
    assert_eq!(
        bench
            .manager
            .deliver_official("cli", &Served(first.clone())),
        Err(NOT_IN_CATALOG.to_owned())
    );
    bench
        .manager
        .set_official_catalog(vec![entry(&first, None)]);
    assert!(bench.manager.serves_official("cli"));
    approve_v2(&bench);
    let installed = bench
        .manager
        .deliver_official("cli", &Served(first))
        .unwrap()
        .unwrap();
    assert_eq!(installed.version, "1.0.0");
    assert!(bench.manager.is_running("cli"), "migrated and started");
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_ok());
    let second = archive("1.1.0", "");
    let mut moved = entry(&second, None);
    moved.version = "1.1.0".into();
    bench.manager.set_official_catalog(vec![moved]);
    let mut listed = vec![shown("cli"), shown("other")];
    bench.manager.show_officials(&mut listed);
    assert_eq!(listed[0].state, OfficialPluginState::Installed);
    assert_eq!(listed[0].update.as_deref(), Some("1.1.0"));
    assert_eq!(listed[1].state, OfficialPluginState::Available);
    let updated = bench
        .manager
        .deliver_official("cli", &Served(second))
        .unwrap()
        .unwrap();
    assert_eq!(updated.previous.as_deref(), Some("1.0.0"));
    assert!(bench.manager.is_running("cli"));
    assert_eq!(read_receipts(&bench.data)["cli"].version, "1.1.0");
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_ok());
}
