use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ardia_shell::{DirectorySource, RuntimeConfig, ShellRuntime, ThemePalette};
use ardia_telemetry::plugins_v3::{self as telemetry, Event, Failure, Timing};
use ardia_ui::plugins::disclosure::AccessToggle;
use ardia_ui::shell_widgets::{WidgetPolicy, plugin_widgets};
use parking_lot::{Mutex, RwLock};

use super::discovery::{self, Found, Source};
use super::env::V3Env;
use super::grants::{self, GrantBook};
use super::host::{self, CtxParts, PluginCtx, ThemeInfo};
use super::manifest::ManifestV3;
use super::pillars::{self, Pillars};
use super::ui::{UiOp, UiSink};

pub const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
pub const STOP_TIMEOUT: Duration = Duration::from_secs(2);
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(4);
pub const CLOSING: &str = "Ardia is closing";
pub const STALE_REVIEW: &str =
    "It changed while you were reviewing it. Review the updated card first, then turn it on.";
pub const MAX_INSTALL_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_INSTALL_FILES: usize = 4096;

#[path = "manager_ops.rs"]
mod ops;

#[path = "manager_catalog.rs"]
mod catalog;

#[path = "manager_delivery.rs"]
mod delivery;

pub use ops::theme_info;

pub struct ManagerConfig {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub isolated: bool,
    pub persist_grants: bool,
}

struct Running {
    ctx: Arc<PluginCtx>,
    runtime: ShellRuntime,
    source: Source,
    dir: PathBuf,
    pillars: Option<Arc<Pillars>>,
}

struct Entry {
    found: Found,
    running: Option<Running>,
    problems: Vec<String>,
    announced: bool,
}

#[derive(Clone, Default)]
struct PushedPalette {
    palette: Option<ThemePalette>,
    revision: u64,
}

pub struct Manager {
    config: ManagerConfig,
    env: Arc<dyn V3Env>,
    ui: Arc<dyn UiSink>,
    theme: Arc<RwLock<ThemeInfo>>,
    palette: RwLock<PushedPalette>,
    book: Mutex<GrantBook>,
    plugins: Mutex<BTreeMap<String, Entry>>,
    lifecycle: Mutex<()>,
    stopped: AtomicBool,
    pending_work: AtomicUsize,
    folder_watch: Mutex<Option<Arc<crate::folder_watch::FolderWatcher>>>,
    cdp_routes: Arc<host::cdp::Routes>,
    pillar_shared: Arc<pillars::Shared>,
    programs: Arc<super::programs::Linker>,
    official_installs: Mutex<BTreeMap<String, Arc<AtomicBool>>>,
    official_transport: Mutex<Option<Arc<dyn crate::plugins::official::Download>>>,
}

struct WorkGuard(Arc<Manager>);

impl WorkGuard {
    fn enter(manager: &Arc<Manager>) -> Self {
        manager.pending_work.fetch_add(1, Ordering::AcqRel);
        WorkGuard(Arc::clone(manager))
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.0.pending_work.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Manager {
    pub fn new(config: ManagerConfig, env: Arc<dyn V3Env>, ui: Arc<dyn UiSink>) -> Arc<Manager> {
        let book = if config.persist_grants {
            GrantBook::load(&config.data_dir)
        } else {
            GrantBook::in_memory()
        };
        let pillar_shared =
            pillars::Shared::new(&config.data_dir, Arc::clone(&env), config.persist_grants);
        let programs = Arc::new(super::programs::Linker::new(
            &config.data_dir,
            config.isolated,
        ));
        let official_transport = (!config.isolated).then(|| {
            Arc::new(crate::plugins::official::HttpDownload)
                as Arc<dyn crate::plugins::official::Download>
        });
        Arc::new(Manager {
            config,
            env,
            ui,
            theme: Arc::new(RwLock::new(theme_info(&ThemePalette::default(), true, 0))),
            palette: RwLock::new(PushedPalette::default()),
            book: Mutex::new(book),
            plugins: Mutex::new(BTreeMap::new()),
            lifecycle: Mutex::new(()),
            stopped: AtomicBool::new(false),
            pending_work: AtomicUsize::new(0),
            folder_watch: Mutex::new(None),
            cdp_routes: Arc::default(),
            pillar_shared,
            programs,
            official_installs: Mutex::new(BTreeMap::new()),
            official_transport: Mutex::new(official_transport),
        })
    }

    #[cfg(test)]
    pub fn settled(&self) -> bool {
        self.pending_work.load(Ordering::Acquire) == 0
    }

    #[cfg(test)]
    pub fn theme_snapshot(&self) -> (ThemeInfo, Option<ThemePalette>, u64) {
        let pushed = self.palette.read();
        (
            self.theme.read().clone(),
            pushed.palette.clone(),
            pushed.revision,
        )
    }

    #[cfg(test)]
    pub fn runtime_palette(&self, id: &str) -> Option<Arc<ardia_shell::ThemePalette>> {
        self.plugins
            .lock()
            .get(id)
            .and_then(|entry| entry.running.as_ref())
            .map(|running| running.runtime.palette())
    }

    pub fn roots(&self) -> [(PathBuf, Source); 2] {
        discovery::roots(&self.config.data_dir, &self.config.config_dir)
    }

    pub fn start(self: &Arc<Self>) {
        let started = Instant::now();
        self.discover();
        telemetry::took(Timing::Discovery, started.elapsed());
        let keep: BTreeSet<String> = self
            .ids()
            .into_iter()
            .filter(|id| {
                self.effective(id)
                    .is_some_and(|effective| effective.enabled)
            })
            .collect();
        self.pillar_shared.reconcile_orphans(keep);
        self.reconcile_programs_at_start();
        self.migrate_at_start();
        for id in self.ids() {
            if self
                .effective(&id)
                .is_some_and(|effective| effective.enabled)
                && let Err(problem) = self.enable(&id)
            {
                log::warn!(target: "ardia_app::plugins::v3", "{id} didn't start: {problem}");
            }
        }
        self.watch_folders();
        self.env.changed();
        self.upgrade_legacy_officials();
    }

    pub fn profiles_changed(&self) {
        self.pillar_shared.profiles_changed();
    }

    pub fn discover(&self) {
        let _serial = self.lifecycle.lock();
        self.discover_locked();
    }

    fn discover_locked(&self) {
        let found = discovery::discover(&self.roots());
        let listed: BTreeSet<String> = found.iter().map(|found| found.id.clone()).collect();
        let mut fresh = Vec::new();
        let mut stale = Vec::new();
        {
            let book = self.book.lock();
            let mut plugins = self.plugins.lock();
            stale.extend(
                plugins
                    .iter()
                    .filter(|(id, entry)| entry.running.is_some() && !listed.contains(*id))
                    .map(|(id, _)| id.clone()),
            );
            plugins.retain(|id, entry| entry.running.is_some() || listed.contains(id));
            for found in found {
                let problems = found.manifest.as_ref().err().cloned().unwrap_or_default();
                if !problems.is_empty() {
                    telemetry::failed(Failure::Manifest);
                }
                match plugins.get_mut(&found.id) {
                    Some(entry) => {
                        if entry.running.as_ref().is_some_and(|running| {
                            !still_approved(&found, running, book.get(&found.id))
                        }) {
                            stale.push(found.id.clone());
                        }
                        entry.problems = problems;
                        entry.found = found;
                    }
                    None => {
                        telemetry::note(Event::Discovered);
                        let awaiting = found.manifest.is_ok() && book.get(&found.id).is_none();
                        if awaiting {
                            telemetry::note(Event::AwaitingReview);
                            fresh.push(
                                found
                                    .manifest
                                    .as_ref()
                                    .map(|manifest| manifest.name.clone())
                                    .unwrap_or_default(),
                            );
                        }
                        plugins.insert(
                            found.id.clone(),
                            Entry {
                                found,
                                running: None,
                                problems,
                                announced: awaiting,
                            },
                        );
                    }
                }
            }
        }
        for id in &stale {
            if self.disable_locked(id) {
                log::warn!(target: "ardia_app::plugins::v3", "{id} stopped: its plugin.json changed, so it needs a fresh review");
            }
        }
        if !stale.is_empty() {
            self.plugins
                .lock()
                .retain(|id, entry| entry.running.is_some() || listed.contains(id));
        }
        for name in fresh {
            self.env.toast(
                &format!("{name} wants access"),
                "Review what it can do in Settings › Plugins, then turn it on.",
            );
        }
    }

    fn manifest(&self, id: &str) -> Option<ManifestV3> {
        self.plugins
            .lock()
            .get(id)
            .and_then(|entry| entry.found.manifest.as_ref().ok().cloned())
    }

    fn folder(&self, id: &str) -> Option<PathBuf> {
        self.plugins
            .lock()
            .get(id)
            .map(|entry| entry.found.dir.clone())
    }

    fn effective(&self, id: &str) -> Option<grants::Effective> {
        let manifest = self.manifest(id)?;
        let book = self.book.lock();
        Some(grants::effective(&manifest, book.get(id)?))
    }

    pub fn running(&self, id: &str) -> Option<Arc<PluginCtx>> {
        self.plugins.lock().get(id).and_then(|entry| {
            entry
                .running
                .as_ref()
                .map(|running| Arc::clone(&running.ctx))
        })
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.running(id).is_some()
    }

    pub fn ids(&self) -> Vec<String> {
        self.plugins.lock().keys().cloned().collect()
    }

    pub fn enable(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let _serial = self.lifecycle.lock();
        self.enable_locked(id)
    }

    fn enable_locked(self: &Arc<Self>, id: &str) -> Result<(), String> {
        if self.closing() {
            return Err(CLOSING.into());
        }
        if self.is_running(id) {
            return Ok(());
        }
        let started = Instant::now();
        let (dir, source, manifest) = {
            let plugins = self.plugins.lock();
            let entry = plugins
                .get(id)
                .ok_or_else(|| format!("there's no plugin {id}"))?;
            let manifest = entry
                .found
                .manifest
                .clone()
                .map_err(|problems| problems.join("; "))?;
            (entry.found.dir.clone(), entry.found.source, manifest)
        };
        let manifest = self.runtime_manifest(id, &dir, manifest)?;
        let effective = {
            let book = self.book.lock();
            let grants = book
                .get(id)
                .ok_or("it hasn't been approved in Settings › Plugins")?;
            grants::effective(&manifest, grants)
        };
        if !effective.enabled {
            return Err("it's turned off or asks for new access".into());
        }
        let storage_dir = host::storage::storage_dir(&self.config.data_dir, id);
        std::fs::create_dir_all(&storage_dir).map_err(|error| error.to_string())?;
        let ctx = PluginCtx::new(CtxParts {
            id: id.to_owned(),
            dir: dir.clone(),
            storage_dir,
            config_dir: self.config.config_dir.clone(),
            manifest: manifest.clone(),
            effective,
            isolated: self.config.isolated,
            env: Arc::clone(&self.env),
            ui: Arc::clone(&self.ui),
            theme: Arc::clone(&self.theme),
            cdp_routes: Arc::clone(&self.cdp_routes),
        });
        let pillars = if pillars::wanted(&manifest) {
            match Pillars::new(&ctx, &self.pillar_shared) {
                Ok(pillars) => {
                    pillars.prime();
                    let parked = Arc::clone(&pillars);
                    ctx.teardown.on_close(Box::new(move || parked.park()));
                    Some(pillars)
                }
                Err(problem) => {
                    ctx.teardown.close();
                    if let Some(entry) = self.plugins.lock().get_mut(id) {
                        entry.problems = vec![problem.clone()];
                    }
                    return Err(problem);
                }
            }
        } else {
            None
        };
        let mut modules = host::modules(&ctx, pillars.as_ref());
        modules.extend(self.programs_module(&ctx));
        let widgets = plugin_widgets(&WidgetPolicy {
            tab_viewport: effective.tab_viewport,
            webview_origins: if effective.webview_origins {
                manifest.capabilities.webview.clone()
            } else {
                Vec::new()
            },
        });
        let mut config = RuntimeConfig::new(Arc::new(DirectorySource::new(dir.clone())))
            .widgets(Arc::new(widgets))
            .carry(crate::counted::stamp, crate::counted::deliver_stamped);
        config.thread_name = format!("ardia-plugin-{id}");
        let started_palette = self.palette.read().clone();
        if let Some(palette) = started_palette.palette.clone() {
            config = config.palette(palette);
        }
        for module in &modules {
            config = config.host_module(module.clone());
        }
        let runtime = match ShellRuntime::spawn(config) {
            Ok(runtime) => runtime,
            Err(error) => {
                ctx.teardown.close();
                telemetry::failed(Failure::Runtime);
                return Err(error.message);
            }
        };
        ctx.attach(&runtime, &modules);
        if let Some(main) = manifest.main.as_deref()
            && let Err(error) = runtime.load_while(main, LOAD_TIMEOUT, || !self.closing())
        {
            ctx.teardown.close();
            self.ui.send(UiOp::Release { owner: ctx.owner() });
            ctx.detach();
            if self.closing() {
                runtime.shutdown(Duration::ZERO);
                return Err(CLOSING.into());
            }
            runtime.shutdown(STOP_TIMEOUT);
            telemetry::failed(Failure::Entrypoint);
            let problem = format!("{main}: {}", error.message);
            if let Some(entry) = self.plugins.lock().get_mut(id) {
                entry.problems = vec![problem.clone()];
            }
            return Err(problem);
        }
        self.mount_contributions(&ctx, &runtime);
        let current_palette = self.palette.read();
        let mut plugins = self.plugins.lock();
        let refused = if self.closing() {
            Some(CLOSING.to_owned())
        } else if !plugins.contains_key(id) {
            Some(format!("{id} was removed while it started"))
        } else {
            None
        };
        if let Some(problem) = refused {
            drop(plugins);
            drop(current_palette);
            ctx.teardown.close();
            self.ui.send(UiOp::Release { owner: ctx.owner() });
            ctx.detach();
            runtime.shutdown(if self.closing() {
                Duration::ZERO
            } else {
                STOP_TIMEOUT
            });
            return Err(problem);
        }
        let joined = (Arc::clone(&ctx), runtime.clone());
        if let Some(entry) = plugins.get_mut(id) {
            entry.problems.clear();
            entry.running = Some(Running {
                ctx,
                runtime,
                source,
                dir,
                pillars: pillars.clone(),
            });
        }
        drop(plugins);
        if current_palette.revision != started_palette.revision
            && let Some(palette) = current_palette.palette.clone()
        {
            let (ctx, runtime) = joined;
            runtime.set_palette(palette);
            let info = self.theme.read().to_json();
            ctx.emit(host::theme::MODULE, host::theme::CHANGED, &info);
        }
        drop(current_palette);
        self.env.theme_stale();
        if let Some(pillars) = &pillars {
            pillars.start();
        }
        self.link_programs(id);
        telemetry::note(Event::Enabled);
        telemetry::took(Timing::Enable, started.elapsed());
        Ok(())
    }

    pub fn disable(&self, id: &str) -> bool {
        let _serial = self.lifecycle.lock();
        self.disable_locked(id)
    }

    fn disable_locked(&self, id: &str) -> bool {
        let stopped = self.stop_locked(id, true);
        self.unlink_programs(id, false);
        if !stopped {
            self.retire_leftovers(id);
        }
        stopped
    }

    fn retire_leftovers(&self, id: &str) {
        if self.pillar_shared.holds(id) {
            self.pillar_shared
                .retire_plugin(id, pillars::latest_generation());
        }
    }

    fn start_or_retire(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let started = self.enable_locked(id);
        if started.is_err() || !self.is_running(id) {
            self.unlink_programs(id, false);
            self.retire_leftovers(id);
        }
        started
    }

    fn stop_locked(&self, id: &str, retire: bool) -> bool {
        let running = self
            .plugins
            .lock()
            .get_mut(id)
            .and_then(|entry| entry.running.take());
        let Some(Running {
            ctx,
            runtime,
            pillars,
            ..
        }) = running
        else {
            return false;
        };
        let started = Instant::now();
        if let Some(pillars) = pillars.filter(|_| retire) {
            pillars.retire();
        }
        ctx.teardown.close();
        self.ui.send(UiOp::Release { owner: ctx.owner() });
        ctx.detach();
        if !runtime.shutdown(STOP_TIMEOUT) {
            telemetry::failed(Failure::Teardown);
        }
        telemetry::note(Event::Disabled);
        telemetry::took(Timing::Teardown, started.elapsed());
        true
    }

    pub fn reload(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let _serial = self.lifecycle.lock();
        self.stop_locked(id, false);
        self.discover_locked();
        telemetry::note(Event::Reloaded);
        self.start_or_retire(id)
    }

    pub fn set_grant(&self, id: &str, toggle: AccessToggle, on: bool) -> Result<bool, String> {
        self.grant(id, toggle, on, None)
    }

    fn grant(
        &self,
        id: &str,
        toggle: AccessToggle,
        on: bool,
        reviewed: Option<&str>,
    ) -> Result<bool, String> {
        let mut book = self.book.lock();
        let manifest = self.manifest(id);
        if on && let Some(reviewed) = reviewed {
            let matches = |manifest: &ManifestV3| manifest.capability_hash() == reviewed;
            let on_disk = self
                .folder(id)
                .and_then(|dir| discovery::load(&dir, id))
                .and_then(Result::ok);
            if !manifest.as_ref().is_some_and(matches) || !on_disk.as_ref().is_some_and(matches) {
                return Err(STALE_REVIEW.to_owned());
            }
        }
        let changed = match manifest {
            Some(manifest) => book.set(&manifest, toggle, on),
            None if toggle == AccessToggle::Enabled && !on => book.turn_off(id),
            None => Ok(false),
        };
        drop(book);
        if changed == Ok(true) {
            telemetry::note(Event::GrantChanged);
        }
        changed
    }

    pub fn reconcile(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let _serial = self.lifecycle.lock();
        self.reconcile_locked(id)
    }

    fn reconcile_locked(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let wanted = self
            .manifest(id)
            .and_then(|manifest| Some((self.effective(id)?, manifest)))
            .filter(|(effective, _)| effective.enabled);
        match (wanted, self.running(id)) {
            (Some((effective, manifest)), Some(ctx)) => {
                if ctx.effective == effective && ctx.manifest == manifest {
                    return Ok(());
                }
                self.stop_locked(id, false);
                self.start_or_retire(id)
            }
            (Some(_), None) => self.enable_locked(id),
            (None, Some(_)) => {
                self.disable_locked(id);
                Ok(())
            }
            (None, None) => Ok(()),
        }
    }

    fn closing(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

fn still_approved(found: &Found, running: &Running, grants: Option<&grants::Grants>) -> bool {
    found.source == running.source
        && found.dir == running.dir
        && found.manifest.as_ref().is_ok_and(|manifest| {
            manifest.capability_hash() == running.ctx.manifest.capability_hash()
                && grants.is_some_and(|grants| grants::effective(manifest, grants).enabled)
        })
}
