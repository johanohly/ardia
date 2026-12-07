pub mod bridge;
pub mod bridge_resources;
pub mod bridge_shim;
pub mod capabilities;
pub mod contributions;
pub mod crx;
pub mod discovery;
pub mod env;
pub mod extensions;
pub mod extensions_round;
pub mod grants;
pub mod host;
pub mod inflight;
pub mod journal;
pub mod lane;
pub mod manager;
pub mod manifest;
pub mod migrate;
pub mod official;
pub mod pillars;
pub mod pillars_shared;
pub mod program_decls;
pub mod programs;
pub mod scripts;
pub mod settings_route;
pub mod staging;
pub mod style_shim;
pub mod themes;
pub mod ui;
pub mod url_match;
pub mod verified_source;
pub mod webkit_bridge;

#[cfg(test)]
mod attempt_tests;
#[cfg(test)]
mod bridge_tests;
#[cfg(test)]
mod cleanup_tests;
#[cfg(test)]
mod confine_tests;
#[cfg(test)]
mod defer_tests;
#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod inflight_tests;
#[cfg(test)]
mod late_tests;
#[cfg(all(test, unix))]
mod official_guard_tests;
#[cfg(all(test, unix))]
mod official_repair_tests;
#[cfg(all(test, unix))]
mod official_trust_tests;
#[cfg(test)]
mod pillars_tests;
#[cfg(test)]
mod programs_tests;
#[cfg(test)]
mod reply_tests;
#[cfg(test)]
mod review_live_tests;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod rollback_tests;
#[cfg(test)]
mod settle_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod theme_bell_tests;

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::Poll;

use ardia_state::{BrowserState, BrowserStore, Interest, Subscription, Topics, WindowId};
use futures::task::AtomicWaker;
use gpui::WindowAppearance;

pub use manager::{Manager, ManagerConfig};

use crate::coordinator::AppCoordinator;

pub struct ThemeBell {
    rung: AtomicBool,
    waker: AtomicWaker,
}

impl ThemeBell {
    pub const fn new() -> Self {
        Self {
            rung: AtomicBool::new(true),
            waker: AtomicWaker::new(),
        }
    }

    pub fn ring(&self) {
        self.rung.store(true, Ordering::Release);
        self.waker.wake();
    }

    pub async fn rung(&self) {
        std::future::poll_fn(|task| {
            self.waker.register(task.waker());
            if self.rung.swap(false, Ordering::AcqRel) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }

    #[cfg(test)]
    pub fn take_ring(&self) -> bool {
        self.rung.swap(false, Ordering::AcqRel)
    }
}

impl Default for ThemeBell {
    fn default() -> Self {
        Self::new()
    }
}

pub fn watch_theme(
    cx: &mut gpui::App,
    bell: Arc<ThemeBell>,
    mut push: impl FnMut(&mut gpui::AsyncApp) -> ControlFlow<()> + 'static,
) {
    cx.spawn(async move |cx| {
        loop {
            bell.rung().await;
            if push(cx).is_break() {
                break;
            }
        }
    })
    .detach();
}

pub fn ring_on_theme_changes(store: &BrowserStore, bell: &Arc<ThemeBell>) -> Subscription {
    let bell = Arc::clone(bell);
    let topics = Topics::SETTINGS | Topics::PROFILES | Topics::FOCUS | Topics::WINDOWS;
    store.subscribe(Interest::Topics(topics), move |_| bell.ring())
}

pub fn create(coordinator: &Arc<AppCoordinator>, data_dir: &Path, scratch: bool) -> Arc<Manager> {
    let home = super::folders::home_dir();
    let config_dir = super::folders::config_dir_for(data_dir, scratch, home.as_deref());
    Manager::new(
        ManagerConfig {
            data_dir: data_dir.to_path_buf(),
            config_dir,
            isolated: scratch || coordinator.config().background,
            persist_grants: true,
        },
        Arc::new(env::CoordinatorV3Env::new(Arc::downgrade(coordinator))),
        coordinator.plugin_ui.clone(),
    )
}

pub fn start_in_background(manager: &Arc<Manager>) {
    let manager = Arc::clone(manager);
    let spawned = crate::counted::thread_under(
        "ardia-plugins-v3-start",
        crate::counted::token(),
        move || manager.start(),
    );
    if spawned.is_err() {
        log::warn!(target: "ardia_app::plugins::v3", "couldn't start programmable plugins");
    }
}

pub fn deliver_official_in_background(
    manager: &Arc<Manager>,
    name: &str,
) -> futures::channel::oneshot::Receiver<Result<(), String>> {
    let (answer, reply) = futures::channel::oneshot::channel();
    let manager = Arc::clone(manager);
    let name = name.to_owned();
    let spawned = crate::counted::thread_under(
        "ardia-plugins-v3-official",
        crate::counted::token(),
        move || {
            let delivered = manager
                .deliver_official(&name, &crate::plugins::official::HttpDownload)
                .map(|_| ());
            manager.notify_changed();
            let _ = answer.send(delivered);
        },
    );
    if spawned.is_err() {
        log::warn!(target: "ardia_app::plugins::v3", "couldn't start the official plugin download");
    }
    reply
}

fn plugin_look(
    state: &BrowserState,
    appearance: WindowAppearance,
) -> Option<(WindowId, ardia_ui::look::Look)> {
    let window = host::browser::focused_window(state, false)?;
    let look = ardia_ui::look::Look::uncounted(state, window.as_str(), appearance);
    Some((window, look))
}

struct Pushed {
    manager: Weak<Manager>,
    window: WindowId,
    look: ardia_ui::look::Look,
}

impl Pushed {
    fn covers(
        &self,
        manager: &Arc<Manager>,
        state: &BrowserState,
        appearance: WindowAppearance,
    ) -> bool {
        std::ptr::eq(self.manager.as_ptr(), Arc::as_ptr(manager))
            && host::browser::focused_window(state, false).as_ref() == Some(&self.window)
            && self
                .look
                .is_current(state, self.window.as_str(), appearance)
    }
}

pub fn install_ui(cx: &mut gpui::App, coordinator: &Arc<AppCoordinator>) {
    let firing = Arc::downgrade(coordinator);
    let fired: ui::CommandFired = Arc::new(move |owner, command| {
        if let Some(manager) = firing.upgrade().and_then(|c| c.plugins_v3()) {
            manager.fire(owner, command);
        }
    });
    ui::install(
        cx,
        &coordinator.plugin_ui,
        coordinator.config().background || coordinator.config().scratch,
        fired,
    );
    let bell = Arc::clone(coordinator.theme_bell());
    let watch = ring_on_theme_changes(coordinator.store(), &bell);
    let watched = Arc::downgrade(coordinator);
    let mut pushed: Option<Pushed> = None;
    watch_theme(cx, bell, move |cx| {
        let _watch = &watch;
        let Some(coordinator) = watched.upgrade() else {
            return ControlFlow::Break(());
        };
        let Some(manager) = coordinator.plugins_v3() else {
            return if coordinator.is_shutting_down() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            };
        };
        if !manager.has_running() {
            return ControlFlow::Continue(());
        }
        let state = coordinator.store().snapshot();
        let appearance = cx.update(|cx| cx.window_appearance());
        if pushed
            .as_ref()
            .is_some_and(|last| last.covers(&manager, &state, appearance))
        {
            return ControlFlow::Continue(());
        }
        if let Some((window, look)) = plugin_look(&state, appearance) {
            manager.set_theme(ardia_ui::shell_widgets::shell_palette(&look.p), look.dark);
            pushed = Some(Pushed {
                manager: Arc::downgrade(&manager),
                window,
                look,
            });
        }
        ControlFlow::Continue(())
    });
}
