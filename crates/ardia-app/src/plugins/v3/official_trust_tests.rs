use std::sync::Arc;
use std::time::{Duration, Instant};

use ardia_ui::host::{LinkedProgram, PluginDetail};
use ardia_ui::plugins::model::{PluginRemoval, RemovalIdentity};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::manager::{Manager, ManagerConfig};
use super::manifest::parse;
use super::official::tests::{archive, entry, saved};
use super::official::{TAMPERED_OFFICIAL, read_receipts};
use super::programs::{LinkState, Request, v3_places};
use super::programs_tests::{
    Bench, NoBrowser, Quiet, bench, enable, launcher, programs_manifest, tool, trust, write_plugin,
};
use super::settings_route::{LegacyPlugins, Route};
use crate::plugins::programs::tests::{program_file, write_script};

#[derive(Default)]
struct Legacy {
    listed: Mutex<bool>,
    removed: Mutex<Vec<String>>,
}

impl LegacyPlugins for Legacy {
    fn detail(&self, name: &str) -> Option<PluginDetail> {
        (*self.listed.lock()).then(|| PluginDetail {
            name: name.to_owned(),
            title: "Legacy copy".into(),
            official: true,
            ..PluginDetail::default()
        })
    }

    fn removal_identity(&self, _name: &str) -> Option<RemovalIdentity> {
        (*self.listed.lock()).then(|| RemovalIdentity {
            official: true,
            folder_id: "legacy".into(),
        })
    }

    fn remove_confirmed(&self, name: &str, confirmed: &RemovalIdentity) -> PluginRemoval {
        assert_eq!(confirmed.folder_id, "legacy");
        self.removed.lock().push(name.to_owned());
        *self.listed.lock() = false;
        PluginRemoval {
            removed: true,
            reason: None,
        }
    }

    fn linked_programs(&self, _name: &str) -> Vec<LinkedProgram> {
        vec![LinkedProgram {
            program: "legacy-ardia".into(),
            version: None,
        }]
    }
}

fn install_cli(bench: &Bench) {
    let good = archive("1.0.0", "");
    bench.manager.set_official_catalog(vec![entry(&good, None)]);
    bench
        .manager
        .install_official_archive("cli", &saved(bench, &good))
        .unwrap();
    enable(&bench.manager, "cli");
}

fn removes_through_v3(route: &Route<'_>, bench: &Bench) {
    let detail = route.detail("cli").expect("a v3 detail");
    assert_eq!(detail.title, "Command Line");
    assert_eq!(detail.version.as_deref(), Some("1.0.0"));
    assert_eq!(detail.programs, vec!["ardia".to_owned()]);
    assert!(detail.official && detail.active);
    assert_eq!(
        route.linked_programs("cli"),
        vec![LinkedProgram {
            program: "ardia".into(),
            version: Some("1.0.0".into()),
        }]
    );
    let identity = route.removal_identity("cli").unwrap();
    assert!(identity.folder_id.starts_with("v3:"), "{identity:?}");
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_ok());
    let removal = route.remove("cli", &identity);
    assert!(removal.removed, "{removal:?}");
    assert!(!bench.manager.official_root().join("cli").exists());
    assert!(read_receipts(&bench.data).is_empty());
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_err());
}

#[test]
fn settings_detail_removal_and_path_status_reach_the_manager_that_owns_the_install() {
    let bench = bench();
    let legacy = Legacy::default();
    let route = Route {
        v3: Some(&bench.manager),
        legacy: Some(&legacy),
    };
    install_cli(&bench);
    removes_through_v3(&route, &bench);
    assert!(legacy.removed.lock().is_empty(), "v3 only: nothing else");
    assert!(route.detail("cli").is_none());
    *legacy.listed.lock() = true;
    install_cli(&bench);
    removes_through_v3(&route, &bench);
    assert_eq!(
        *legacy.removed.lock(),
        vec!["cli".to_owned()],
        "the legacy copy goes too"
    );
    *legacy.listed.lock() = true;
    assert_eq!(route.detail("cli").unwrap().title, "Legacy copy");
    let identity = route.removal_identity("cli").unwrap();
    assert_eq!(identity.folder_id, "legacy");
    assert_eq!(route.linked_programs("cli")[0].program, "legacy-ardia");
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

fn installed_then_tampered(bench: &Bench) -> Vec<super::super::folders::PinEntry> {
    let first = manager_at(bench);
    let good = archive("1.0.0", "");
    first.set_official_catalog(vec![entry(&good, None)]);
    first
        .install_official_archive("cli", &saved(bench, &good))
        .unwrap();
    enable(&first, "cli");
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_ok());
    first.shutdown();
    let catalog = first.official_catalog();
    drop(first);
    let program = bench.config.join("plugins/cli/bin/ardia");
    std::fs::write(&program, "#!/bin/sh\necho tampered\n").unwrap();
    catalog
}

#[test]
fn a_copy_tampered_while_closed_loses_its_commands_at_start() {
    let bench = bench();
    let catalog = installed_then_tampered(&bench);
    let second = manager_at(&bench);
    second.set_official_catalog(catalog);
    second.start();
    assert!(!second.is_running("cli"));
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_err());
    second.shutdown();
}

#[test]
fn enabling_a_tampered_copy_withdraws_its_commands() {
    let bench = bench();
    let catalog = installed_then_tampered(&bench);
    let second = manager_at(&bench);
    second.set_official_catalog(catalog);
    second.discover();
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_ok());
    assert_eq!(second.enable("cli"), Err(TAMPERED_OFFICIAL.to_owned()));
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "ardia")).is_err());
    second.shutdown();
}

#[test]
fn a_receipted_copy_that_omits_official_still_fails_closed_on_relink() {
    let bench = bench();
    let dir = bench.config.join("plugins").join("kit");
    let text = programs_manifest("kit", "1.0.0", &tool("kit-tool"), "");
    write_plugin(&dir, &text, &["kit-tool"]);
    trust(&bench, "kit", &dir);
    let manifest = parse(&text).unwrap();
    let linked = bench.manager.programs().link(Request {
        id: "kit".into(),
        dir: dir.clone(),
        approved_hash: manifest.capability_hash(),
        manifest,
        official: false,
    });
    assert!(
        matches!(linked, Some(LinkState::Linked { .. })),
        "{linked:?}"
    );
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "kit-tool")).is_ok());
    write_script(&dir.join("bin").join(program_file("kit-tool")), "swapped");
    assert_eq!(
        bench.manager.programs().relink("kit"),
        Ok(LinkState::Failed(TAMPERED_OFFICIAL.into()))
    );
    assert!(std::fs::symlink_metadata(launcher(&bench.scratch, "kit-tool")).is_err());
}

fn stored(bench: &Bench, id: &str, key: &str) -> Value {
    let file = bench.data.join("PluginStorage").join(id).join("kv.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let value = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .map(|doc| doc[key].clone())
            .unwrap_or(Value::Null);
        if !value.is_null() {
            return value;
        }
        assert!(Instant::now() < deadline, "{id} never stored {key}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_lazily_imported_module_changed_after_the_check_is_refused() {
    let bench = bench();
    let dir = bench.config.join("plugins").join("keys");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "manifest": 3, "id": "keys", "name": "Keys", "main": "main.ts",
        "capabilities": { "shortcuts": true },
        "contributes": { "shortcuts": [{ "command": "keys.go", "keys": "mod-alt-g" }] }
    });
    std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(
        dir.join("main.ts"),
        r#"
import { fired } from "ardia/shortcuts";
import { set } from "ardia/storage";
set("started", true);
fired.on(() => import("./lazy.js").then((m) => set("lazy", m.value), () => set("lazy", "refused")));
"#,
    )
    .unwrap();
    std::fs::write(dir.join("lazy.js"), r#"export const value = "verified";"#).unwrap();
    trust(&bench, "keys", &dir);
    enable(&bench.manager, "keys");
    assert_eq!(stored(&bench, "keys", "started"), json!(true));
    std::fs::write(dir.join("lazy.js"), r#"export const value = "tampered";"#).unwrap();
    assert!(bench.manager.fire("plugin:keys", "keys.go"));
    assert_eq!(stored(&bench, "keys", "lazy"), json!("refused"));
    bench.manager.shutdown();
}
