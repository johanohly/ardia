use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};

use super::discovery::read_manifest_text;
use super::manifest::{self, ManifestV3};
use super::official::{TAMPERED_OFFICIAL, read_receipts, trusted_copy};
use super::program_decls::reserved_by;
use crate::plugins::after_update::{self, Run};
use crate::plugins::folders::{PinEntry, bundled_pin};
use crate::plugins::legacy_install::{self, Adoption, LegacyInstall};
use crate::plugins::official::Pinned;
use crate::plugins::programs::{self, Places, Program, registry_refusal};
use crate::plugins::records::approval_hash;

pub const STORE: &str = "ProgramsV3";
pub const SPOOFED_OFFICIAL: &str = "it says it's one of Ardia's official plugins, but it isn't the copy Ardia's catalog pins, so its programs stay off PATH";
pub const NO_FOLDER: &str = "its folder couldn't be read";
pub const ADOPTION_BUSY: &str = "the old ardia install's installer kept its folder locked, so nothing changed; quit it and try again";
pub const UNREVIEWED: &str = "its plugin.json changed since you approved it, so its programs stay off PATH until you review it again";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    Linking,
    Linked {
        linked: Vec<String>,
        failed: BTreeMap<String, String>,
        bin_dir: String,
        version: String,
    },
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub id: String,
    pub dir: PathBuf,
    pub manifest: ManifestV3,
    pub official: bool,
    pub approved_hash: String,
}

#[derive(Default)]
struct Book {
    states: BTreeMap<String, (u64, LinkState)>,
    requests: BTreeMap<String, (Request, Option<Arc<Pinned>>)>,
    generation: u64,
}

pub struct Linker {
    data_dir: PathBuf,
    isolated: bool,
    places: Mutex<Option<Result<Places, String>>>,
    legacy_home: Mutex<Option<String>>,
    catalog: RwLock<Vec<PinEntry>>,
    book: Arc<Mutex<Book>>,
    serial: Mutex<()>,
    after_updates: Mutex<Vec<JoinHandle<()>>>,
}

pub fn v3_places(legacy: Places) -> Places {
    let mut places = legacy.clone();
    places.store = legacy.store.with_file_name(STORE);
    places.handoff = Some(legacy.store);
    places
}

fn instance() -> Option<String> {
    std::env::var("ARDIA_INSTANCE").ok()
}

fn programs_of(manifest: &ManifestV3) -> Vec<Program> {
    manifest
        .contributions
        .programs
        .iter()
        .map(|program| Program {
            name: program.name.clone(),
            path: program.path.clone(),
        })
        .collect()
}

fn still_reviewed(request: &Request, text: &str) -> bool {
    manifest::parse(text).is_ok_and(|live| {
        live.id == request.id
            && live.capability_hash() == request.approved_hash
            && live.contributions.programs == request.manifest.contributions.programs
    })
}

pub fn refusal(request: &Request, official: bool, pin: &[PinEntry]) -> Option<String> {
    if request.manifest.official && !official {
        return Some(SPOOFED_OFFICIAL.to_owned());
    }
    let claims = reserved_by(pin);
    request
        .manifest
        .contributions
        .programs
        .iter()
        .find_map(|program| {
            registry_refusal(&claims, &program.name, &request.id, official).or_else(|| {
                (program.claim && !(official && claims.get(&program.name) == Some(&request.id)))
                    .then(|| {
                        format!(
                            "{} can only claim a name Ardia's catalog keeps for it",
                            program.name
                        )
                    })
            })
        })
}

impl Linker {
    pub fn new(data_dir: &Path, isolated: bool) -> Linker {
        Linker {
            data_dir: data_dir.to_path_buf(),
            isolated,
            places: Mutex::new(None),
            legacy_home: Mutex::new(None),
            catalog: RwLock::new(bundled_pin()),
            book: Arc::default(),
            serial: Mutex::new(()),
            after_updates: Mutex::new(Vec::new()),
        }
    }

    pub fn set_places(&self, places: Result<Places, String>) {
        *self.places.lock() = Some(places);
    }

    pub fn places(&self) -> Result<Places, String> {
        self.places
            .lock()
            .get_or_insert_with(|| {
                let home = crate::plugins::folders::home_dir();
                programs::places_for(
                    &self.data_dir,
                    self.isolated,
                    home.as_deref(),
                    instance().as_deref(),
                )
                .map(v3_places)
            })
            .clone()
    }

    pub fn set_legacy_home(&self, home: Option<String>) {
        *self.legacy_home.lock() = home;
    }

    pub fn catalog(&self) -> Vec<PinEntry> {
        self.catalog.read().clone()
    }

    pub fn set_catalog(&self, catalog: Vec<PinEntry>) {
        *self.catalog.write() = catalog;
    }

    fn begin(&self, id: &str) -> u64 {
        let mut book = self.book.lock();
        book.generation += 1;
        let generation = book.generation;
        book.states
            .insert(id.to_owned(), (generation, LinkState::Linking));
        generation
    }

    fn finish(&self, id: &str, generation: u64, state: LinkState) -> LinkState {
        let mut book = self.book.lock();
        if book.states.get(id).is_some_and(|(at, _)| *at == generation) {
            book.states
                .insert(id.to_owned(), (generation, state.clone()));
        }
        state
    }

    pub fn state(&self, id: &str) -> Option<LinkState> {
        self.book
            .lock()
            .states
            .get(id)
            .map(|(_, state)| state.clone())
    }

    pub fn link(&self, request: Request) -> Option<LinkState> {
        if request.manifest.contributions.programs.is_empty() {
            self.forget(&request.id);
            return None;
        }
        let pinned = self.verify(&request);
        let _serial = self.serial.lock();
        self.book
            .lock()
            .requests
            .insert(request.id.clone(), (request.clone(), pinned.clone()));
        Some(self.link_locked(&request, pinned))
    }

    fn verify(&self, request: &Request) -> Option<Arc<Pinned>> {
        let receipts = read_receipts(&self.data_dir);
        (request.official || request.manifest.official || receipts.contains_key(&request.id))
            .then(|| trusted_copy(&self.catalog(), &receipts, &request.id, &request.dir))
            .flatten()
    }

    fn link_locked(&self, request: &Request, pinned: Option<Arc<Pinned>>) -> LinkState {
        let generation = self.begin(&request.id);
        let state = match self.link_now(request, pinned, generation) {
            Ok(state) => state,
            Err(reason) => {
                ardia_telemetry::counts::count("plugin_v3_programs_refused");
                if reason == TAMPERED_OFFICIAL || reason == SPOOFED_OFFICIAL {
                    self.withdraw_untrusted(&request.id);
                }
                LinkState::Failed(reason)
            }
        };
        self.finish(&request.id, generation, state)
    }

    fn withdraw_untrusted(&self, id: &str) {
        if let Ok(places) = self.places() {
            programs::withdraw(id, &places, false);
        }
    }

    fn link_now(
        &self,
        request: &Request,
        pinned: Option<Arc<Pinned>>,
        generation: u64,
    ) -> Result<LinkState, String> {
        let catalog = self.catalog();
        let receipted = read_receipts(&self.data_dir).contains_key(&request.id);
        let official = pinned.is_some();
        if let Some(reason) = refusal(request, official, &catalog) {
            return Err(reason);
        }
        if receipted && !official {
            return Err(TAMPERED_OFFICIAL.to_owned());
        }
        let mut places = self.places()?;
        if !official {
            places.handoff = None;
        }
        let folder_id =
            crate::plugins::folders::folder_id(&request.dir).ok_or(NO_FOLDER.to_owned())?;
        let text = read_manifest_text(&request.dir).ok_or(NO_FOLDER.to_owned())?;
        if !still_reviewed(request, &text) {
            return Err(UNREVIEWED.into());
        }
        let approved = approval_hash(&text, &folder_id);
        let version = Some(request.manifest.version.as_str()).filter(|v| !v.is_empty());
        let adoption = official
            .then(|| self.legacy_install(&request.id, &catalog))
            .flatten();
        let linked = programs::install_adopting(
            &request.id,
            &request.dir,
            &folder_id,
            &approved,
            version,
            &programs_of(&request.manifest),
            &places,
            adoption.as_ref(),
            pinned.clone(),
        )?;
        if linked.adoption == Adoption::Busy {
            return Err(ADOPTION_BUSY.into());
        }
        if let Some(pinned) = pinned {
            self.after_update(request, &places, &linked.version, pinned, generation);
        }
        Ok(LinkState::Linked {
            linked: linked.linked,
            failed: linked
                .refused
                .into_iter()
                .map(|(name, refused)| (name, refused.reason))
                .collect(),
            bin_dir: places.bin_dir.display().to_string(),
            version: linked.version,
        })
    }

    fn after_update(
        &self,
        request: &Request,
        places: &Places,
        version: &str,
        pinned: Arc<Pinned>,
        generation: u64,
    ) {
        let Some(run) = self.after_update_run(request, places, version, pinned, generation) else {
            return;
        };
        let carried = crate::counted::carried();
        let spawned = std::thread::Builder::new()
            .name("plugin-v3-after-update".into())
            .spawn(move || {
                let _counting = carried.enter();
                after_update::run_steps(after_update::runs(), &run);
            });
        match spawned {
            Ok(handle) => self.after_updates.lock().push(handle),
            Err(_) => {
                log::warn!(target: "ardia_app::plugins::v3", "the commands after an update couldn't start")
            }
        }
    }

    fn after_update_run(
        &self,
        request: &Request,
        places: &Places,
        version: &str,
        pinned: Arc<Pinned>,
        generation: u64,
    ) -> Option<Run> {
        let steps: Vec<(String, Vec<String>)> = request
            .manifest
            .contributions
            .programs
            .iter()
            .flat_map(|program| {
                program
                    .after_update
                    .iter()
                    .map(move |arguments| (program.path.clone(), arguments.clone()))
            })
            .collect();
        if steps.is_empty() || !after_update::needs_run(places, &request.id, version) {
            return None;
        }
        let book = Arc::clone(&self.book);
        let id = request.id.clone();
        Some(Run {
            plugin: request.id.clone(),
            version: version.to_owned(),
            steps,
            environment: after_update::child_environment(places, &self.data_dir, None),
            places: places.clone(),
            trusted: Box::new(move |folder| programs::still_pinned(folder, &pinned)),
            still_asked: Box::new(move || {
                book.lock()
                    .states
                    .get(&id)
                    .is_some_and(|(at, _)| *at == generation)
            }),
        })
    }

    fn legacy_install(&self, id: &str, catalog: &[PinEntry]) -> Option<LegacyInstall> {
        let spec = catalog
            .iter()
            .find(|entry| entry.name == id)?
            .legacy_install
            .as_ref()?;
        let home = crate::plugins::folders::home_dir();
        let cli_home = self.legacy_home.lock().clone().or_else(|| {
            instance().and_then(|text| {
                crate::plugins::official::instance_value(&text, legacy_install::CLI_HOME_KEY)
            })
        });
        legacy_install::resolve(
            id,
            spec,
            home.as_deref(),
            self.isolated,
            cli_home.as_deref(),
        )
    }

    pub fn join_after_updates(&self) {
        let handles = std::mem::take(&mut *self.after_updates.lock());
        for handle in handles {
            let _ = handle.join();
        }
    }

    pub fn relink(&self, id: &str) -> Result<LinkState, String> {
        let _serial = self.serial.lock();
        let (request, pinned) = self
            .book
            .lock()
            .requests
            .get(id)
            .cloned()
            .ok_or("its programs aren't linked while it's off")?;
        Ok(self.link_locked(&request, pinned))
    }

    fn forget(&self, id: &str) {
        let mut book = self.book.lock();
        book.generation += 1;
        book.states.remove(id);
        book.requests.remove(id);
    }

    pub fn unlink(&self, id: &str, uninstalled: bool) {
        let _serial = self.serial.lock();
        let had = self.book.lock().requests.contains_key(id);
        self.forget(id);
        let Ok(places) = self.places() else {
            return;
        };
        if !had && !places.plugin_store(id).exists() {
            return;
        }
        if uninstalled {
            programs::remove(id, &places);
        } else {
            programs::withdraw(id, &places, false);
        }
    }

    pub fn reconcile(&self, eligible: &BTreeSet<String>, installed: &BTreeSet<String>) {
        let _serial = self.serial.lock();
        let Ok(places) = self.places() else {
            return;
        };
        if !places.store.exists() {
            return;
        }
        let stale: Vec<String> = std::fs::read_dir(&places.store)
            .map(|dir| {
                dir.filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .filter(|id| manifest::valid_id(id) && !eligible.contains(id))
                    .collect()
            })
            .unwrap_or_default();
        {
            let mut book = self.book.lock();
            for id in &stale {
                book.states.remove(id);
                book.requests.remove(id);
            }
        }
        programs::withdraw_all_but(eligible, &places, installed);
        for id in stale.iter().filter(|id| !installed.contains(*id)) {
            programs::remove(id, &places);
        }
    }

    pub fn status(&self, id: &str, manifest: &ManifestV3) -> Value {
        let names: Vec<&str> = manifest
            .contributions
            .programs
            .iter()
            .map(|program| program.name.as_str())
            .collect();
        let shaped = |state: &str, linked: &[String], failed: Vec<Value>, bin: Option<&str>| json!({ "state": state, "linked": linked, "failed": failed, "binDir": bin });
        if names.is_empty() {
            return shaped("none", &[], Vec::new(), None);
        }
        match self.state(id) {
            None | Some(LinkState::Linking) => shaped("linking", &[], Vec::new(), None),
            Some(LinkState::Failed(reason)) => shaped(
                "failed",
                &[],
                names
                    .iter()
                    .map(|name| json!({ "name": name, "reason": reason }))
                    .collect(),
                None,
            ),
            Some(LinkState::Linked {
                linked,
                failed,
                bin_dir,
                ..
            }) => {
                let failed: Vec<Value> = failed
                    .iter()
                    .map(|(name, reason)| json!({ "name": name, "reason": reason }))
                    .collect();
                let state = if failed.is_empty() {
                    "linked"
                } else {
                    "failed"
                };
                shaped(state, &linked, failed, Some(&bin_dir))
            }
        }
    }
}
