use std::collections::BTreeSet;

use ardia_ui::plugins::model::{PluginPrograms, ProgramsStatus};

use super::super::legacy_install::{Adoption, LegacyInstall};
use super::super::programs::{self, Places, Program};
use super::PluginService;

pub const NO_PLACES: &str = "this copy of Ardia doesn't put programs on PATH";
pub const NO_PROGRAMS: &str = "This plugin has no programs.";
pub const LINKING_NOW: &str = "Its programs are being put on PATH now.";

pub type ProgramJob = Box<dyn FnOnce() + Send>;
type Offered = (String, String, Vec<Program>, String, Option<String>);

#[derive(Clone, Debug)]
pub struct ProgramsEntry {
    pub hash: String,
    pub request: u64,
    pub status: ProgramsStatus,
}

static AFTER_UPDATES: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

struct LinkJob {
    name: String,
    listing: super::super::folders::Listing,
    hash: String,
    version: Option<String>,
    programs: Vec<Program>,
    after_update: Vec<(String, Vec<String>)>,
    adoption: Option<LegacyInstall>,
    request: u64,
    places: Places,
}

pub const ADOPTION_RETRIES: u32 = 6;
pub const ADOPTION_RETRYING: &str =
    "the old ardia install's installer holds its folder; trying again shortly";
pub const ADOPTION_LOCKED: &str = "the old ardia install's installer kept its folder locked, so nothing changed; quit it and try again";
pub const ADOPTION_FAILED: &str =
    "it's on PATH, but the old ardia install couldn't be switched over to it; try again";
pub const ADOPTION_RETRY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

fn cli_home() -> Option<String> {
    std::env::var("ARDIA_INSTANCE").ok().and_then(|text| {
        super::super::official::instance_value(&text, super::super::legacy_install::CLI_HOME_KEY)
    })
}

fn refusal_counts(linked: &programs::Linked) -> Vec<&'static str> {
    let mut fields: Vec<&'static str> = linked
        .refused
        .values()
        .map(|refusal| match refusal.cause {
            programs::Cause::Name => "program_link_cause_name",
            programs::Cause::BinFolder => "program_link_cause_bin_folder",
            programs::Cause::BinShared => "program_link_cause_bin_shared",
            programs::Cause::Shadowed => "program_link_cause_shadowed",
            programs::Cause::Taken => "program_link_cause_taken",
            programs::Cause::OtherPlugin => "program_link_cause_other_plugin",
            programs::Cause::Busy => "program_link_cause_busy",
            programs::Cause::Io => "program_link_cause_io",
        })
        .collect();
    if linked.kept.is_some() && !linked.refused.is_empty() {
        fields.push("program_links_kept");
    }
    fields
}

impl PluginService {
    pub fn set_program_places(&self, places: Result<Places, String>) {
        self.state.lock().program_places = Some(places);
    }

    fn queue_program_job(&self, job: ProgramJob) {
        let carried = crate::counted::carried();
        let job: ProgramJob = Box::new(move || {
            let _counting = carried.enter();
            job()
        });
        let mut state = self.state.lock();
        let queue = state.program_jobs.get_or_insert_with(|| {
            let (send, jobs) = std::sync::mpsc::channel::<ProgramJob>();
            std::thread::Builder::new()
                .name("plugin-programs".into())
                .spawn(move || {
                    for job in jobs {
                        job();
                    }
                })
                .ok();
            send
        });
        if let Err(std::sync::mpsc::SendError(job)) = queue.send(job) {
            state.program_jobs = None;
            drop(state);
            std::thread::spawn(job);
        }
    }

    fn places(&self) -> Result<Places, String> {
        self.state
            .lock()
            .program_places
            .clone()
            .unwrap_or_else(|| Err(NO_PLACES.to_owned()))
    }

    fn with_programs(&self) -> Vec<Offered> {
        let state = self.state.lock();
        state
            .active_names()
            .into_iter()
            .filter_map(|name| {
                let manifest = state.active(&name)?;
                if manifest.contributes.programs.is_empty() {
                    return None;
                }
                let hash = state.listings.get(&name)?.hash.clone()?;
                let programs = manifest
                    .contributes
                    .programs
                    .iter()
                    .map(|p| Program {
                        name: p.name.clone(),
                        path: p.path.clone(),
                    })
                    .collect();
                Some((
                    name,
                    manifest.title.clone(),
                    programs,
                    hash,
                    manifest.version.clone(),
                ))
            })
            .collect()
    }

    fn retry_control_at_launch(&self) {
        let has_control = {
            let state = self.state.lock();
            state
                .listings
                .keys()
                .filter_map(|name| state.active(name))
                .any(|manifest| manifest.permissions.control)
        };
        if has_control && self.env.control_on() {
            self.env.ensure_control_socket();
        }
        if !self.state.lock().can_retry_control() {
            return;
        }
        let consent = ardia_telemetry::counts::consent_in_scope();
        let me = self.me.clone();
        self.env.on_main(Box::new(move || {
            if let Some(service) = me.upgrade() {
                ardia_telemetry::counts::counting_under(consent, || {
                    service.retry_control_on_main();
                });
            }
        }));
    }

    fn retry_control_on_main(&self) {
        if !self.env.control_stopped_itself() {
            return;
        }
        let retry = {
            let mut state = self.state.lock();
            let retry = state.can_retry_control();
            state.control_retried |= retry;
            retry
        };
        if retry {
            self.env.restore_control_at_launch();
        }
    }

    pub(super) fn reconcile_programs(&self) {
        self.retry_control_at_launch();
        let active = self.with_programs();
        let names: BTreeSet<String> = active.iter().map(|(n, ..)| n.clone()).collect();
        let places = self.places();
        let official: BTreeSet<String> = self.folders.pin.iter().map(|e| e.name.clone()).collect();
        let (withdrawn, sweep) = {
            let mut state = self.state.lock();
            let withdrawn: Vec<String> = state
                .programs
                .keys()
                .filter(|n| !names.contains(*n))
                .cloned()
                .collect();
            for name in &withdrawn {
                state.programs.remove(name);
            }
            let sweep = places.is_ok() && !state.programs_swept;
            if sweep {
                state.programs_swept = true;
            }
            (withdrawn, sweep)
        };
        if sweep {
            self.count_adoptions_waiting();
        }
        if let Ok(places) = &places {
            let places = places.clone();
            let keep_names = names;
            self.queue_program_job(Box::new(move || {
                if sweep {
                    programs::withdraw_all_but(&keep_names, &places, &official);
                }
                for name in withdrawn {
                    programs::withdraw(&name, &places, official.contains(&name));
                }
            }));
        }
        for (name, _, programs, hash, version) in active {
            let stale = self
                .state
                .lock()
                .programs
                .get(&name)
                .is_none_or(|entry| entry.hash != hash);
            if stale {
                self.link_programs(&name, programs, hash, version);
            }
        }
    }

    fn link_programs(
        &self,
        name: &str,
        programs: Vec<Program>,
        hash: String,
        version: Option<String>,
    ) {
        let claims = programs::registry_claims(&self.folders.pin);
        let (request, listing, after_update) = {
            let mut state = self.state.lock();
            let after_update: Vec<(String, Vec<String>)> = state
                .active(name)
                .map(|m| {
                    m.contributes
                        .programs
                        .iter()
                        .flat_map(|p| {
                            p.after_update
                                .iter()
                                .map(move |arguments| (p.path.clone(), arguments.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            state.next_program_request += 1;
            let request = state.next_program_request;
            state.programs.insert(
                name.to_owned(),
                ProgramsEntry {
                    hash: hash.clone(),
                    request,
                    status: ProgramsStatus::Linking,
                },
            );
            (request, state.listings.get(name).cloned(), after_update)
        };
        let Some(listing) = listing else {
            return self.finish_link(name, request, Err("it changed while linking".into()));
        };
        let built_in = listing.official && !listing.legacy;
        if let Some(reason) = programs
            .iter()
            .find_map(|p| programs::registry_refusal(&claims, &p.name, name, built_in))
        {
            return self.finish_link(name, request, Err(reason));
        }
        let places = match self.places() {
            Ok(places) => places,
            Err(reason) => return self.finish_link(name, request, Err(reason)),
        };
        let job = LinkJob {
            name: name.to_owned(),
            listing,
            hash,
            version,
            programs,
            after_update,
            adoption: built_in.then(|| self.legacy_install_of(name)).flatten(),
            request,
            places,
        };
        let me = self.me.clone();
        self.queue_program_job(Box::new(move || {
            let Some(service) = me.upgrade() else {
                return;
            };
            let outcome = service
                .folders
                .approved_folder(&job.listing, &job.hash)
                .and_then(|folder| {
                    programs::install_adopting(
                        &job.name,
                        &folder,
                        &job.listing.folder_id,
                        &job.hash,
                        job.version.as_deref(),
                        &job.programs,
                        &job.places,
                        job.adoption.as_ref(),
                        None,
                    )
                })
                .and_then(|linked| {
                    let settled = service.settle_adoption(&job, linked.adoption);
                    if linked.adoption == Adoption::Busy {
                        return Err(if settled {
                            ADOPTION_RETRYING
                        } else {
                            ADOPTION_LOCKED
                        }
                        .to_owned());
                    }
                    service.run_after_update(&job, &linked.version);
                    let refusals = refusal_counts(&linked);
                    let mut refused: std::collections::BTreeMap<String, String> = linked
                        .refused
                        .into_iter()
                        .map(|(program, refusal)| (program, refusal.reason))
                        .collect();
                    if linked.adoption == Adoption::Failed
                        && let Some(entry) = job.adoption.as_ref()
                    {
                        refused.insert(entry.program.clone(), ADOPTION_FAILED.to_owned());
                    }
                    let status = ProgramsStatus::Linked {
                        linked: linked.linked,
                        refused: refused.into_iter().collect(),
                        bin_dir: job.places.bin_dir.display().to_string(),
                    };
                    Ok((status, refusals))
                });
            if outcome
                .as_ref()
                .is_err_and(|reason| reason == ADOPTION_RETRYING)
            {
                return;
            }
            let refusals = outcome
                .as_ref()
                .map(|(_, refusals)| refusals.clone())
                .unwrap_or_default();
            service.finish_link_counted(
                &job.name,
                job.request,
                outcome.map(|(status, _)| status),
                &refusals,
            );
        }));
    }

    fn legacy_install_of(&self, name: &str) -> Option<LegacyInstall> {
        let spec = self
            .folders
            .pin
            .iter()
            .find(|e| e.name == name)?
            .legacy_install
            .clone()?;
        let home = super::super::folders::home_dir();
        let isolated = self.state.lock().isolated;
        super::super::legacy_install::resolve(
            name,
            &spec,
            home.as_deref(),
            isolated,
            cli_home().as_deref(),
        )
    }

    fn count_adoptions_waiting(&self) {
        let waiting: Vec<LegacyInstall> = {
            let state = self.state.lock();
            self.folders
                .pin
                .iter()
                .filter(|e| state.active(&e.name).is_none())
                .filter_map(|e| {
                    let spec = e.legacy_install.as_ref()?;
                    let home = super::super::folders::home_dir();
                    super::super::legacy_install::resolve(
                        &e.name,
                        spec,
                        home.as_deref(),
                        state.isolated,
                        cli_home().as_deref(),
                    )
                })
                .collect()
        };
        if waiting.is_empty() {
            return;
        }
        self.queue_program_job(Box::new(move || {
            for entry in waiting {
                if super::super::legacy_install::installed(&entry) {
                    ardia_telemetry::counts::count("plugin_adoptions_waiting");
                }
            }
        }));
    }

    fn settle_adoption(&self, job: &LinkJob, adoption: Adoption) -> bool {
        let tries = {
            let mut state = self.state.lock();
            let book = &mut state.adoption_tries;
            if adoption != Adoption::Busy {
                book.remove(&job.name);
                if adoption == Adoption::Adopted {
                    ardia_telemetry::counts::count("program_adoptions");
                }
                return false;
            }
            let tries = book.entry(job.name.clone()).or_insert(0);
            *tries += 1;
            *tries
        };
        if tries > ADOPTION_RETRIES {
            self.state.lock().adoption_tries.remove(&job.name);
            log::warn!("[plugins] the old ardia install stayed locked, so it wasn't taken over");
            return false;
        }
        let me = self.me.clone();
        let name = job.name.clone();
        let request = job.request;
        let carried = crate::counted::carried();
        let spawned = std::thread::Builder::new()
            .name("plugin-adoption-retry".into())
            .spawn(move || {
                let _counting = carried.enter();
                std::thread::sleep(ADOPTION_RETRY_WAIT);
                let Some(service) = me.upgrade() else {
                    return;
                };
                let current = {
                    let mut state = service.state.lock();
                    let current = state
                        .programs
                        .get(&name)
                        .is_some_and(|entry| entry.request == request);
                    if current {
                        state.programs.remove(&name);
                    }
                    current
                };
                if current {
                    service.reconcile_programs();
                }
            });
        if spawned.is_err() {
            log::warn!("[plugins] the old ardia install couldn't be tried again");
        }
        spawned.is_ok()
    }

    fn run_after_update(&self, job: &LinkJob, version: &str) {
        if job.after_update.is_empty()
            || !job.listing.official
            || job.listing.legacy
            || !super::super::after_update::needs_run(&job.places, &job.name, version)
        {
            return;
        }
        let Ok(Some(pinned)) =
            programs::pinned_copy_of(&job.listing.folder, &job.listing.folder_id)
        else {
            return;
        };
        let me = self.me.clone();
        let name = job.name.clone();
        let request = job.request;
        let cli_home = cli_home();
        let run = super::super::after_update::Run {
            plugin: job.name.clone(),
            version: version.to_owned(),
            steps: job.after_update.clone(),
            environment: super::super::after_update::child_environment(
                &job.places,
                &self.folders.data_dir,
                cli_home.as_deref(),
            ),
            places: job.places.clone(),
            trusted: Box::new({
                let pinned = std::sync::Arc::clone(&pinned);
                move |folder| programs::still_pinned(folder, &pinned)
            }),
            pinned: Some(pinned),
            still_asked: Box::new(move || {
                me.upgrade().is_some_and(|service| {
                    service
                        .state
                        .lock()
                        .programs
                        .get(&name)
                        .is_some_and(|entry| entry.request == request)
                })
            }),
        };
        let carried = crate::counted::carried();
        let spawned = std::thread::Builder::new()
            .name("plugin-after-update".into())
            .spawn(move || {
                let _counting = carried.enter();
                let _one_at_a_time = AFTER_UPDATES.lock();
                super::super::after_update::run_steps(super::super::after_update::runs(), &run);
            });
        if spawned.is_err() {
            log::warn!("[plugins] the commands after an update couldn't start");
        }
    }

    fn finish_link(&self, name: &str, request: u64, outcome: Result<ProgramsStatus, String>) {
        self.finish_link_counted(name, request, outcome, &[]);
    }

    fn finish_link_counted(
        &self,
        name: &str,
        request: u64,
        outcome: Result<ProgramsStatus, String>,
        refusals: &[&'static str],
    ) {
        {
            let mut state = self.state.lock();
            let Some(entry) = state
                .programs
                .get_mut(name)
                .filter(|e| e.request == request)
            else {
                return;
            };
            match &outcome {
                Ok(ProgramsStatus::Linked { refused, .. }) if !refused.is_empty() => {
                    ardia_telemetry::counts::count("program_link_failures");
                    for field in refusals {
                        ardia_telemetry::counts::count(field);
                    }
                }
                Ok(_) => ardia_telemetry::counts::count("program_links"),
                Err(_) => {
                    ardia_telemetry::counts::count("program_link_failures");
                    ardia_telemetry::counts::count("program_link_cause_other");
                }
            }
            entry.status = outcome.unwrap_or_else(|reason| ProgramsStatus::Failed { reason });
        }
        self.env.notify();
    }

    pub(super) fn programs_view(&self) -> Vec<PluginPrograms> {
        let active = self.with_programs();
        let state = self.state.lock();
        active
            .into_iter()
            .map(|(name, title, programs, hash, _)| PluginPrograms {
                status: state
                    .programs
                    .get(&name)
                    .filter(|e| e.hash == hash)
                    .map_or(ProgramsStatus::Linking, |e| e.status.clone()),
                plugin: name,
                title,
                programs: programs.into_iter().map(|p| p.name).collect(),
            })
            .collect()
    }

    pub(super) fn relink_plugin_programs(&self, plugin: &str) -> Result<(), String> {
        {
            let mut state = self.state.lock();
            let has_programs = state
                .active(plugin)
                .is_some_and(|m| !m.contributes.programs.is_empty());
            if !has_programs {
                return Err(NO_PROGRAMS.to_owned());
            }
            if state
                .programs
                .get(plugin)
                .is_some_and(|e| e.status == ProgramsStatus::Linking)
            {
                return Err(LINKING_NOW.to_owned());
            }
            state.programs.remove(plugin);
        }
        self.reconcile_programs();
        self.env.notify();
        Ok(())
    }

    pub fn linked_programs(&self, plugin: &str) -> Vec<ardia_ui::host::LinkedProgram> {
        let Some((_, _, _, hash, version)) = self
            .with_programs()
            .into_iter()
            .find(|(name, ..)| name == plugin)
        else {
            return Vec::new();
        };
        let state = self.state.lock();
        match state.programs.get(plugin).filter(|e| e.hash == hash) {
            Some(ProgramsEntry {
                status: ProgramsStatus::Linked { linked, .. },
                ..
            }) => linked
                .iter()
                .map(|program| ardia_ui::host::LinkedProgram {
                    program: program.clone(),
                    version: version.clone(),
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn remove_plugin_programs(&self, plugin: &str) -> bool {
        if self.state.lock().programs.remove(plugin).is_some() {
            ardia_telemetry::counts::count("program_unlinks");
        }
        self.places()
            .map(|places| programs::remove(plugin, &places))
            .unwrap_or(true)
    }
}
