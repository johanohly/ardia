use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ardia_shell::{MountSpec, ShellRuntime, ThemePalette};
use ardia_telemetry::plugins_v3::{self as telemetry, Event};
use ardia_ui::chrome_slots::SlotId;
use ardia_ui::plugins::disclosure::{AccessDisclosure, AccessToggle, ToggleState};
use serde_json::json;

use super::super::discovery;
use super::super::grants;
use super::super::host::{self, PluginCtx, ThemeInfo};
use super::super::manifest::{MANIFEST_FILE, valid_id};
use super::super::pillars::Pillars;
use super::super::ui::{DockMount, ShortcutBind, SlotMount, UiOp, ViewMount};
use super::{
    MAX_INSTALL_BYTES, MAX_INSTALL_FILES, Manager, PushedPalette, Running, SHUTDOWN_BUDGET,
    STALE_REVIEW, STOP_TIMEOUT, WorkGuard,
};

impl Manager {
    pub(super) fn watched_paths(&self) -> Vec<String> {
        let mut all = Vec::new();
        for (root, _) in self.roots() {
            let shown = root.to_string_lossy().into_owned();
            if !all.contains(&shown) {
                all.push(shown);
            }
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let linked = std::fs::symlink_metadata(&path)
                        .is_ok_and(|meta| meta.file_type().is_symlink());
                    if let Some(target) =
                        linked.then(|| std::fs::canonicalize(&path).ok()).flatten()
                    {
                        let target = target.to_string_lossy().into_owned();
                        if !all.contains(&target) {
                            all.push(target);
                        }
                    }
                }
            }
        }
        all.sort();
        all
    }

    pub fn watch_folders(self: &Arc<Self>) {
        if self.closing() {
            return;
        }
        let weak = Arc::downgrade(self);
        let telemetry = ardia_telemetry::scope::Carried::here();
        let watcher = Arc::new(crate::folder_watch::FolderWatcher::new(Box::new(
            move |_changed| {
                if let Some(manager) = weak.upgrade()
                    && !manager.closing()
                {
                    telemetry.run(|| {
                        manager.discover();
                        manager.env.changed();
                        let current = manager.folder_watch.lock().clone();
                        if let Some(watcher) = current {
                            watcher.watch(manager.watched_paths());
                        }
                    });
                }
            },
        )));
        watcher.watch(self.watched_paths());
        let previous = {
            let mut slot = self.folder_watch.lock();
            if self.closing() {
                drop(slot);
                watcher.stop();
                return;
            }
            slot.replace(watcher)
        };
        if let Some(previous) = previous {
            previous.stop();
        }
    }

    pub fn install_from(self: &Arc<Self>, source: &Path) -> Result<String, String> {
        let text = discovery::read_manifest_text(source)
            .ok_or_else(|| format!("{} has no readable {MANIFEST_FILE}", source.display()))?;
        let manifest =
            super::super::manifest::parse(&text).map_err(|problems| problems.join("; "))?;
        let target = self.roots()[0].0.join(&manifest.id);
        let _serial = self.lifecycle.lock();
        self.stop_locked(&manifest.id, false);
        let staged = target.with_extension("installing");
        let _ = std::fs::remove_dir_all(&staged);
        let mut budget = (MAX_INSTALL_BYTES, MAX_INSTALL_FILES);
        copy_tree(source, &staged, &mut budget).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&staged);
        })?;
        let _ = std::fs::remove_dir_all(&target);
        std::fs::rename(&staged, &target).map_err(|error| error.to_string())?;
        self.discover_locked();
        self.retire_leftovers(&manifest.id);
        self.env.changed();
        Ok(manifest.id)
    }

    pub fn uninstall(&self, id: &str) -> Result<(), String> {
        if !valid_id(id) {
            return Err(format!("{id:?} isn't a plugin id"));
        }
        let _serial = self.lifecycle.lock();
        self.disable_locked(id);
        self.unlink_programs(id, true);
        let installed = self.roots()[0].0.join(id);
        if installed.is_dir() {
            std::fs::remove_dir_all(&installed).map_err(|error| error.to_string())?;
        }
        let forgotten = self.book.lock().forget(id);
        self.plugins.lock().remove(id);
        self.discover_locked();
        self.env.changed();
        forgotten
    }

    pub fn shutdown(&self) -> usize {
        self.stopped.store(true, Ordering::Release);
        let deadline = Instant::now() + SHUTDOWN_BUDGET;
        let watcher = self.folder_watch.lock().take();
        let (stopped, waiting) = std::sync::mpsc::channel();
        let mut stopping = 0;
        if let Some(watcher) = watcher {
            let stopped = stopped.clone();
            let started = crate::counted::thread_under(
                "ardia-plugins-v3-unwatch",
                crate::counted::token(),
                move || {
                    watcher.stop();
                    drop(watcher);
                    let _ = stopped.send(());
                },
            );
            stopping += usize::from(started.is_ok());
        }
        let serial = self.lifecycle.try_lock_until(deadline);
        if serial.is_none() {
            log::warn!(target: "ardia_app::plugins::v3", "a plugin was still starting when Ardia closed");
        }
        let all: Vec<Running> = self
            .plugins
            .lock()
            .values_mut()
            .filter_map(|entry| entry.running.take())
            .collect();
        let count = all.len();
        for Running { ctx, runtime, .. } in all {
            let ui = Arc::clone(&self.ui);
            let stopped = stopped.clone();
            let started = crate::counted::thread_under(
                "ardia-plugins-v3-stop",
                crate::counted::token(),
                move || {
                    ctx.teardown.close();
                    ui.send(UiOp::Release { owner: ctx.owner() });
                    ctx.detach();
                    runtime.shutdown(STOP_TIMEOUT);
                    let _ = stopped.send(());
                },
            );
            stopping += usize::from(started.is_ok());
        }
        drop(stopped);
        for _ in 0..stopping {
            let left = deadline.saturating_duration_since(Instant::now());
            if waiting.recv_timeout(left).is_err() {
                break;
            }
        }
        drop(serial);
        self.pillar_shared.stop();
        if count > 0 {
            telemetry::note_many(Event::ShutDown, count as u64);
        }
        count
    }

    pub fn route_cdp(&self, payload: &serde_json::Value) -> bool {
        self.cdp_routes.route(payload)
    }

    pub fn fire(&self, owner: &str, command: &str) -> bool {
        let Some(ctx) = host::id_of_owner(owner).and_then(|id| self.running(id)) else {
            return false;
        };
        let payload = json!({ "command": command });
        let shortcut = ctx.emit(host::shortcuts::MODULE, host::shortcuts::FIRED, &payload);
        let chrome = ctx.emit(host::chrome::MODULE, host::chrome::COMMAND, &payload);
        shortcut || chrome
    }

    pub fn set_theme(&self, palette: ThemePalette, dark: bool) -> bool {
        let mut pushed = self.palette.write();
        self.pillar_shared.themes.set_dark(dark);
        let info = {
            let mut theme = self.theme.write();
            let info = theme_info(&palette, dark, theme.revision + 1);
            if theme.dark == info.dark && theme.tokens == info.tokens {
                return false;
            }
            *theme = info.clone();
            info
        };
        *pushed = PushedPalette {
            palette: Some(palette.clone()),
            revision: info.revision,
        };
        let running: Vec<(Arc<PluginCtx>, ShellRuntime)> = self
            .plugins
            .lock()
            .values()
            .filter_map(|entry| {
                entry
                    .running
                    .as_ref()
                    .map(|running| (Arc::clone(&running.ctx), running.runtime.clone()))
            })
            .collect();
        for (ctx, runtime) in running {
            runtime.set_palette(palette.clone());
            ctx.emit(host::theme::MODULE, host::theme::CHANGED, &info.to_json());
        }
        true
    }

    pub fn has_running(&self) -> bool {
        self.plugins
            .lock()
            .values()
            .any(|entry| entry.running.is_some())
    }

    pub fn disclosures(&self) -> Vec<AccessDisclosure> {
        let book = self.book.lock();
        self.plugins
            .lock()
            .values()
            .map(|entry| {
                let mut card = match entry.found.manifest.as_ref() {
                    Ok(manifest) => AccessDisclosure {
                        id: manifest.id.clone(),
                        title: manifest.name.clone(),
                        version: manifest.version.clone(),
                        description: manifest.description.clone(),
                        items: grants::access_items(manifest),
                        toggles: grants::toggles(manifest, book.get(&manifest.id)),
                        running: entry.running.is_some(),
                        needs_review: (entry.announced && book.get(&manifest.id).is_none())
                            || grants::needs_review(manifest, book.get(&manifest.id)),
                        problems: entry.problems.clone(),
                        capability_hash: manifest.capability_hash(),
                    },
                    Err(problems) => AccessDisclosure {
                        id: entry.found.id.clone(),
                        title: entry.found.id.clone(),
                        problems: problems.clone(),
                        ..AccessDisclosure::default()
                    },
                };
                if entry.running.is_some() {
                    keep_off_switch(&mut card);
                }
                card
            })
            .collect()
    }

    pub(super) fn mount_contributions(&self, ctx: &Arc<PluginCtx>, runtime: &ShellRuntime) {
        let owner = ctx.owner();
        let manifest = &ctx.manifest;
        if ctx.effective.private_windows {
            self.ui.send(UiOp::PrivateWindows {
                owner: owner.clone(),
                allowed: true,
            });
        }
        let live = Some(Arc::downgrade(ctx));
        let view = |path: &str, export: &str| ViewMount {
            owner: owner.clone(),
            runtime: runtime.clone(),
            spec: MountSpec::new(path).export(export),
            live: live.clone(),
        };
        for dock in &manifest.docks {
            self.ui.send(UiOp::Dock(
                Box::new(DockMount {
                    view: view(&dock.view, &dock.export),
                    id: dock.id.clone(),
                    title: dock.title.clone(),
                    edge: dock.edge,
                }),
                None,
            ));
        }
        for slot in &manifest.slots {
            if slot.slot == SlotId::WindowRoot && !ctx.effective.window_root {
                continue;
            }
            self.ui.send(UiOp::Slot(
                Box::new(SlotMount {
                    view: view(&slot.view, &slot.export),
                    slot: slot.slot,
                    mode: slot.mode,
                    priority: slot.priority,
                    policy: host::chrome::policy(ctx),
                }),
                None,
            ));
        }
        for shortcut in &manifest.shortcuts {
            self.ui.send(UiOp::Bind(
                Box::new(ShortcutBind {
                    owner: owner.clone(),
                    command: shortcut.command.clone(),
                    keys: shortcut.keys.clone(),
                    when: shortcut.when.clone(),
                    live: live.clone(),
                }),
                None,
            ));
        }
    }

    pub fn set_toggle(
        self: &Arc<Self>,
        id: &str,
        toggle: AccessToggle,
        on: bool,
        reviewed: &str,
    ) -> bool {
        let saved = self.grant(id, toggle, on, Some(reviewed));
        match &saved {
            Err(problem) if problem == STALE_REVIEW => {
                self.env.toast("Plugin access wasn't saved", STALE_REVIEW);
                self.env.changed();
                self.refresh_in_background();
                return false;
            }
            Err(problem) => self.report(id, problem),
            Ok(_) => {}
        }
        let stops_a_running_one = toggle == AccessToggle::Enabled && !on && self.is_running(id);
        if saved == Ok(false) && !stops_a_running_one {
            return false;
        }
        let guard = WorkGuard::enter(self);
        let id = id.to_owned();
        let applied =
            crate::counted::thread_under("ardia-plugins-v3", crate::counted::token(), move || {
                let guard = guard;
                if let Err(problem) = guard.0.reconcile(&id) {
                    log::warn!(target: "ardia_app::plugins::v3", "{id}: {problem}");
                }
                guard.0.env.changed();
            });
        if applied.is_err() {
            log::warn!(target: "ardia_app::plugins::v3", "couldn't apply a plugin grant change");
        }
        true
    }

    pub(super) fn refresh_in_background(self: &Arc<Self>) {
        let guard = WorkGuard::enter(self);
        let spawned =
            crate::counted::thread_under("ardia-plugins-v3", crate::counted::token(), move || {
                let guard = guard;
                guard.0.discover();
                guard.0.env.changed();
            });
        if spawned.is_err() {
            log::warn!(target: "ardia_app::plugins::v3", "couldn't refresh plugin manifests");
        }
    }

    pub(super) fn report(&self, id: &str, problem: &str) {
        if let Some(entry) = self.plugins.lock().get_mut(id)
            && !entry.problems.iter().any(|known| known == problem)
        {
            entry.problems.push(problem.to_owned());
        }
        self.env.toast("Plugin access wasn't saved", problem);
        self.env.changed();
    }

    pub fn pillars(&self, id: &str) -> Option<Arc<Pillars>> {
        self.plugins
            .lock()
            .get(id)
            .and_then(|entry| entry.running.as_ref())
            .and_then(|running| running.pillars.clone())
    }

    pub fn settle_extensions(&self, within: Duration) -> bool {
        self.pillar_shared.lane.settle(within)
    }

    pub fn themes(&self) -> Arc<super::super::themes::Themes> {
        Arc::clone(&self.pillar_shared.themes)
    }
}

fn hex(color: gpui::Hsla) -> String {
    let rgba = gpui::Rgba::from(color);
    let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}{:02x}",
        byte(rgba.r),
        byte(rgba.g),
        byte(rgba.b),
        byte(rgba.a)
    )
}

pub fn theme_info(palette: &ThemePalette, dark: bool, revision: u64) -> ThemeInfo {
    let mut tokens: Vec<(String, String)> = palette
        .names()
        .filter_map(|name| palette.get(name).map(|color| (name.to_owned(), hex(color))))
        .collect();
    tokens.sort();
    ThemeInfo {
        dark,
        tokens,
        revision,
    }
}

fn keep_off_switch(card: &mut AccessDisclosure) {
    card.running = true;
    let on = ToggleState {
        toggle: AccessToggle::Enabled,
        on: true,
        available: true,
    };
    card.toggles
        .retain(|state| state.toggle != AccessToggle::Enabled);
    card.toggles.insert(0, on);
}

fn copy_tree(from: &Path, to: &Path, budget: &mut (u64, usize)) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| error.to_string())?;
    for entry in std::fs::read_dir(from).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if budget.1 == 0 {
            return Err(format!("a plugin holds at most {MAX_INSTALL_FILES} files"));
        }
        budget.1 -= 1;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name), budget)?;
        } else if kind.is_file() {
            let size = entry.metadata().map_err(|error| error.to_string())?.len();
            if size > budget.0 {
                return Err(format!(
                    "a plugin holds at most {} MB",
                    MAX_INSTALL_BYTES / 1024 / 1024
                ));
            }
            budget.0 -= size;
            std::fs::copy(entry.path(), to.join(&name)).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}
