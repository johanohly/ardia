pub mod browser;
pub mod cdp;
pub mod chrome;
pub mod clipboard;
pub mod extensions;
pub mod fs;
pub mod fs_guard;
pub mod fs_ops;
#[cfg(windows)]
pub mod fs_ops_windows;
pub mod net;
pub mod process;
pub mod programs;
pub mod scripts;
pub mod secrets;
pub mod shortcuts;
pub mod storage;
pub mod theme;
pub mod worker;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ardia_shell::{Emitted, HostEmitter, HostModule, Responder, ShellRuntime};
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};

use super::env::V3Env;
use super::grants::Effective;
use super::manifest::ManifestV3;
use super::ui::UiSink;

pub const MAX_IO_THREADS: usize = 16;
pub const STALL_NOTE: Duration = Duration::from_secs(10);

pub type Closer = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub struct Teardown {
    closed: AtomicBool,
    closers: Mutex<Vec<Closer>>,
}

impl Teardown {
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn on_close(&self, closer: Closer) -> bool {
        let mut closers = self.closers.lock();
        if self.is_closed() {
            drop(closers);
            closer();
            return false;
        }
        closers.push(closer);
        true
    }

    pub fn close(&self) -> usize {
        let closers = {
            let mut closers = self.closers.lock();
            self.closed.store(true, Ordering::Release);
            std::mem::take(&mut *closers)
        };
        let count = closers.len();
        for closer in closers.into_iter().rev() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(closer)).is_err() {
                ardia_telemetry::plugins_v3::failed(ardia_telemetry::plugins_v3::Failure::Teardown);
            }
        }
        count
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThemeInfo {
    pub dark: bool,
    pub tokens: Vec<(String, String)>,
    pub revision: u64,
}

impl ThemeInfo {
    pub fn to_json(&self) -> Value {
        let tokens: Map<String, Value> = self
            .tokens
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        serde_json::json!({ "dark": self.dark, "tokens": tokens, "revision": self.revision })
    }
}

pub struct PluginCtx {
    pub id: String,
    pub dir: PathBuf,
    pub storage_dir: PathBuf,
    pub config_dir: PathBuf,
    pub manifest: ManifestV3,
    pub effective: Effective,
    pub isolated: bool,
    pub env: Arc<dyn V3Env>,
    pub ui: Arc<dyn UiSink>,
    pub theme: Arc<RwLock<ThemeInfo>>,
    pub teardown: Teardown,
    pub cdp: cdp::Sessions,
    pub cdp_routes: Arc<cdp::Routes>,
    emitters: Mutex<HashMap<(String, String), HostEmitter>>,
    runtime: Mutex<Option<ShellRuntime>>,
    io_threads: Arc<AtomicUsize>,
}

pub struct CtxParts {
    pub id: String,
    pub dir: PathBuf,
    pub storage_dir: PathBuf,
    pub config_dir: PathBuf,
    pub manifest: ManifestV3,
    pub effective: Effective,
    pub isolated: bool,
    pub env: Arc<dyn V3Env>,
    pub ui: Arc<dyn UiSink>,
    pub theme: Arc<RwLock<ThemeInfo>>,
    pub cdp_routes: Arc<cdp::Routes>,
}

impl PluginCtx {
    pub fn new(parts: CtxParts) -> Arc<PluginCtx> {
        Arc::new(PluginCtx {
            id: parts.id,
            dir: parts.dir,
            storage_dir: parts.storage_dir,
            config_dir: parts.config_dir,
            manifest: parts.manifest,
            effective: parts.effective,
            isolated: parts.isolated,
            env: parts.env,
            ui: parts.ui,
            theme: parts.theme,
            teardown: Teardown::default(),
            cdp: cdp::Sessions::default(),
            cdp_routes: parts.cdp_routes,
            emitters: Mutex::new(HashMap::new()),
            runtime: Mutex::new(None),
            io_threads: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn owner(&self) -> String {
        owner_of(&self.id)
    }

    pub fn alive(&self) -> bool {
        !self.teardown.is_closed()
    }

    pub fn attach(&self, runtime: &ShellRuntime, modules: &[HostModule]) {
        let mut emitters = self.emitters.lock();
        for module in modules {
            for export in &module.exports {
                if let Some(emitter) = runtime.emitter(&module.name, &export.name) {
                    emitters.insert((module.name.clone(), export.name.clone()), emitter);
                }
            }
        }
        *self.runtime.lock() = Some(runtime.clone());
    }

    pub fn runtime(&self) -> Option<ShellRuntime> {
        self.runtime.lock().clone()
    }

    pub fn detach(&self) {
        self.emitters.lock().clear();
        self.runtime.lock().take();
    }

    pub fn emit(&self, module: &str, event: &str, payload: &Value) -> bool {
        if !self.alive() {
            return false;
        }
        let emitter = self
            .emitters
            .lock()
            .get(&(module.to_owned(), event.to_owned()))
            .cloned();
        emitter.is_some_and(|emitter| emitter.emit(payload))
    }

    pub fn emit_waiting(
        &self,
        module: &str,
        event: &str,
        payload: &Value,
        keep_waiting: &dyn Fn() -> bool,
    ) -> bool {
        if !self.alive() {
            return false;
        }
        let emitter = self
            .emitters
            .lock()
            .get(&(module.to_owned(), event.to_owned()))
            .cloned();
        let Some(emitter) = emitter else {
            return false;
        };
        let wanted = || self.alive() && keep_waiting();
        loop {
            match emitter.emit_waiting(payload, Instant::now() + STALL_NOTE, &wanted) {
                Emitted::Sent => return true,
                Emitted::Gone => return false,
                Emitted::TooLarge => {
                    log::warn!(target: "ardia_app::plugins::v3", "{} dropped a {module} {event} event too large to deliver", self.id);
                    return false;
                }
                Emitted::Full => {
                    log::debug!(target: "ardia_app::plugins::v3", "{} is slow to take {module} {event}", self.id);
                }
            }
        }
    }

    pub fn io(
        self: &Arc<Self>,
        responder: Responder,
        job: impl FnOnce(&Arc<PluginCtx>) -> Result<Value, String> + Send + 'static,
    ) {
        if !self.alive() {
            return responder.reject(STOPPED);
        }
        let taken = self
            .io_threads
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_IO_THREADS).then_some(n + 1)
            })
            .is_ok();
        if !taken {
            return responder
                .reject("too many calls are running for this plugin; await some first");
        }
        let ctx = Arc::clone(self);
        let counter = Arc::clone(&self.io_threads);
        let spawned = crate::counted::thread_under(
            &format!("ardia-plugin-io-{}", self.id),
            crate::counted::token(),
            move || {
                let outcome = job(&ctx);
                counter.fetch_sub(1, Ordering::AcqRel);
                match outcome {
                    Ok(value) => responder.resolve(value),
                    Err(message) => responder.reject(message),
                }
            },
        );
        if spawned.is_err() {
            self.io_threads.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub fn spawn_thread(
        self: &Arc<Self>,
        label: &str,
        job: impl FnOnce(Arc<PluginCtx>) + Send + 'static,
    ) -> bool {
        if !self.alive() {
            return false;
        }
        let ctx = Arc::clone(self);
        crate::counted::thread_under(
            &format!("ardia-plugin-{label}-{}", self.id),
            crate::counted::token(),
            move || job(ctx),
        )
        .is_ok()
    }
}

pub const STOPPED: &str = "the plugin is stopping";

pub fn owner_of(id: &str) -> String {
    format!("plugin:{id}")
}

pub fn id_of_owner(owner: &str) -> Option<&str> {
    owner.strip_prefix("plugin:")
}

pub fn text_arg(args: &[Value], index: usize, name: &str) -> Result<String, String> {
    args.get(index)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{name} must be a string"))
}

pub fn number_arg(args: &[Value], index: usize, name: &str) -> Result<u64, String> {
    args.get(index)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= 9_007_199_254_740_991.0)
        .map(|n| n as u64)
        .ok_or_else(|| format!("{name} must be a whole number"))
}

pub fn options_arg(args: &[Value], index: usize) -> Map<String, Value> {
    args.get(index)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn modules(
    ctx: &Arc<PluginCtx>,
    pillars: Option<&Arc<super::pillars::Pillars>>,
) -> Vec<HostModule> {
    let caps = &ctx.manifest.capabilities;
    let mut out = vec![storage::module(ctx), theme::module(ctx, pillars)];
    if let Some(pillars) = pillars {
        out.extend(pillars.modules());
    }
    if caps.process.is_some() {
        out.push(process::module(ctx));
    }
    if caps.fs.is_some() {
        out.push(fs::module(ctx));
    }
    if caps.net.is_some() {
        out.push(net::module(ctx));
    }
    if caps.secrets {
        out.push(secrets::module(ctx));
    }
    if caps.clipboard {
        out.push(clipboard::module(ctx));
    }
    if caps.worker {
        out.push(worker::module(ctx));
    }
    if caps.tabs || caps.browser {
        out.push(browser::tabs_module(ctx));
    }
    if caps.browser {
        out.push(browser::browser_module(ctx));
    }
    if caps.cdp {
        out.push(cdp::module(ctx));
    }
    if caps.shortcuts {
        out.push(shortcuts::module(ctx));
    }
    if caps.chrome {
        out.push(chrome::module(ctx));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closers_run_once_in_reverse_and_late_ones_run_at_once() {
        let teardown = Teardown::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        for n in 0..3 {
            let order = Arc::clone(&order);
            assert!(teardown.on_close(Box::new(move || order.lock().push(n))));
        }
        assert_eq!(teardown.close(), 3);
        assert_eq!(*order.lock(), vec![2, 1, 0]);
        let late = Arc::clone(&order);
        assert!(!teardown.on_close(Box::new(move || late.lock().push(9))));
        assert_eq!(*order.lock(), vec![2, 1, 0, 9]);
        assert_eq!(teardown.close(), 0);
    }

    #[test]
    fn owners_round_trip() {
        assert_eq!(id_of_owner(&owner_of("chat")), Some("chat"));
        assert_eq!(id_of_owner("chat"), None);
    }
}
