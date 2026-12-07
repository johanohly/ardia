use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ardia_shell::HostModule;
use ardia_ui::host::{OfficialPlugin, OfficialPluginState};

use super::super::host::{self, PluginCtx};
use super::super::migrate::{self, Migration};
use super::super::official::{
    self, Installed, NOT_IN_CATALOG, NOT_OURS, Package, Receipt, TAMPERED_OFFICIAL,
};
use super::super::programs::{LinkState, Linker, Request};
use super::Manager;
use crate::plugins::folders::PinEntry;
use crate::plugins::official::{Download, Limits};
use crate::plugins::programs::Places;

impl Manager {
    pub fn programs(&self) -> &Arc<Linker> {
        &self.programs
    }

    pub fn set_program_places(&self, places: Result<Places, String>) {
        self.programs.set_places(places);
    }

    pub fn official_catalog(&self) -> Vec<PinEntry> {
        self.programs.catalog()
    }

    pub fn set_official_catalog(&self, catalog: Vec<PinEntry>) {
        self.programs.set_catalog(catalog);
    }

    pub fn official_root(&self) -> PathBuf {
        self.roots()[1].0.clone()
    }

    pub fn is_verified_official(&self, id: &str) -> bool {
        let Some(dir) = self.folder(id) else {
            return false;
        };
        official::verified(
            &self.official_catalog(),
            &official::read_receipts(&self.config.data_dir),
            &self.official_root(),
            id,
            &dir,
        )
    }

    pub fn program_status(&self, id: &str) -> Option<serde_json::Value> {
        let manifest = self.manifest(id)?;
        Some(self.programs.status(id, &manifest))
    }

    pub(super) fn link_programs(&self, id: &str) -> Option<LinkState> {
        let manifest = self.manifest(id)?;
        if manifest.contributions.programs.is_empty() {
            self.programs.unlink(id, false);
            return None;
        }
        let dir = self.folder(id)?;
        let official = dir == self.official_root().join(id);
        let approved_hash = self.book.lock().get(id)?.approved.clone();
        self.programs.link(Request {
            id: id.to_owned(),
            dir,
            manifest,
            official,
            approved_hash,
        })
    }

    pub(super) fn official_runtime_problem(
        &self,
        id: &str,
        dir: &Path,
        claims: bool,
    ) -> Option<String> {
        let receipts = official::read_receipts(&self.config.data_dir);
        let at_official = dir == self.official_root().join(id).as_path();
        if !(claims || (at_official && receipts.contains_key(id))) {
            return None;
        }
        let trusted = official::verified(
            &self.official_catalog(),
            &receipts,
            &self.official_root(),
            id,
            dir,
        );
        (!trusted).then(|| TAMPERED_OFFICIAL.to_owned())
    }

    pub(super) fn reconcile_programs_at_start(&self) {
        let installed: BTreeSet<String> = self.ids().into_iter().collect();
        let eligible: BTreeSet<String> = installed
            .iter()
            .filter(|id| {
                self.manifest(id)
                    .is_some_and(|manifest| !manifest.contributions.programs.is_empty())
                    && self
                        .effective(id)
                        .is_some_and(|effective| effective.enabled)
            })
            .cloned()
            .collect();
        self.programs.reconcile(&eligible, &installed);
    }

    pub(super) fn migrate_at_start(self: &Arc<Self>) {
        let receipts = official::read_receipts(&self.config.data_dir);
        for id in self.ids() {
            if !receipts.contains_key(&id) || self.book.lock().get(&id).is_some() {
                continue;
            }
            match self.migrate_official_v2(&id) {
                Ok(outcome) => {
                    log::info!(target: "ardia_app::plugins::v3", "{id} migration: {outcome:?}")
                }
                Err(problem) => {
                    log::warn!(target: "ardia_app::plugins::v3", "{id} didn't migrate: {problem}")
                }
            }
        }
    }

    pub fn notify_changed(&self) {
        self.env.changed();
    }

    pub fn show_officials(&self, shown: &mut [OfficialPlugin]) {
        let catalog = self.official_catalog();
        let receipts = official::read_receipts(&self.config.data_dir);
        for plugin in shown {
            let Some(receipt) = receipts.get(&plugin.name) else {
                continue;
            };
            plugin.state = OfficialPluginState::Installed;
            plugin.version = Some(receipt.version.clone()).filter(|v| !v.is_empty());
            plugin.update = official::entry(&catalog, &plugin.name)
                .filter(|_| !official::up_to_date(&catalog, &receipts, &plugin.name))
                .map(|entry| entry.version.clone());
        }
    }

    pub fn official_receipt(&self, name: &str) -> Option<Receipt> {
        official::read_receipts(&self.config.data_dir).remove(name)
    }

    pub fn serves_official(&self, name: &str) -> bool {
        official::entry(&self.official_catalog(), name).is_some_and(|entry| entry.v3)
            || self.official_receipt(name).is_some()
    }

    pub fn deliver_official(
        self: &Arc<Self>,
        name: &str,
        transport: &dyn Download,
    ) -> Result<Option<Installed>, String> {
        if !self.serves_official(name) {
            return Err(NOT_IN_CATALOG.into());
        }
        let delivered = self.update_official(name, transport)?;
        self.migrate_official_v2(name)?;
        Ok(delivered)
    }

    pub(super) fn unlink_programs(&self, id: &str, uninstalled: bool) {
        self.programs.unlink(id, uninstalled);
    }

    pub(super) fn programs_module(&self, ctx: &Arc<PluginCtx>) -> Option<HostModule> {
        host::programs::wanted(ctx).then(|| host::programs::module(ctx, &self.programs))
    }

    fn package<'a>(&'a self, entry: &'a PinEntry, root: &'a Path) -> Package<'a> {
        Package {
            data_dir: &self.config.data_dir,
            root,
            entry,
            limits: Limits::default(),
        }
    }

    pub fn install_official_archive(
        self: &Arc<Self>,
        name: &str,
        archive: &Path,
    ) -> Result<Installed, String> {
        let catalog = self.official_catalog();
        let entry = official::entry(&catalog, name).ok_or(NOT_IN_CATALOG)?;
        let root = self.official_root();
        let _serial = self.lifecycle.lock();
        self.stop_locked(name, false);
        let installed = official::install_archive(&self.package(entry, &root), archive);
        self.discover_locked();
        let wanted = self
            .effective(name)
            .is_some_and(|effective| effective.enabled);
        if !wanted {
            self.unlink_programs(name, false);
        } else if let Err(problem) = self.start_or_retire(name) {
            log::warn!(target: "ardia_app::plugins::v3", "{name} didn't start after its update: {problem}");
        }
        self.env.changed();
        installed
    }

    pub fn install_official(
        self: &Arc<Self>,
        name: &str,
        transport: &dyn Download,
    ) -> Result<Installed, String> {
        let catalog = self.official_catalog();
        let entry = official::entry(&catalog, name).ok_or(NOT_IN_CATALOG)?;
        let root = self.official_root();
        let downloaded = official::download(&self.package(entry, &root), transport)?;
        self.install_official_archive(name, &downloaded.archive)
    }

    pub fn update_official(
        self: &Arc<Self>,
        name: &str,
        transport: &dyn Download,
    ) -> Result<Option<Installed>, String> {
        let receipts = official::read_receipts(&self.config.data_dir);
        if official::up_to_date(&self.official_catalog(), &receipts, name) {
            return Ok(None);
        }
        self.install_official(name, transport).map(Some)
    }

    pub fn migrate_official_v2(self: &Arc<Self>, name: &str) -> Result<Migration, String> {
        let _serial = self.lifecycle.lock();
        let discovered = self
            .manifest(name)
            .ok_or_else(|| format!("there's no manifest 3 {name} plugin"))?;
        let catalog = self.official_catalog();
        let snapshot = self
            .folder(name)
            .filter(|dir| *dir == self.official_root().join(name))
            .and_then(|dir| {
                official::verified_manifest(
                    &catalog,
                    &official::read_receipts(&self.config.data_dir),
                    name,
                    &dir,
                )
            })
            .filter(|(_, verified)| verified.capability_hash() == discovered.capability_hash());
        let manifest = snapshot
            .as_ref()
            .map_or(discovered, |(_, verified)| verified.clone());
        let approved =
            snapshot.is_some() && migrate::legacy_approved(&self.config.data_dir, &catalog, name);
        let outcome = {
            let mut book = self.book.lock();
            migrate::carry_over(&mut book, &manifest, snapshot.is_some(), approved)?
        };
        if outcome == Migration::Migrated {
            self.enable_locked(name)?;
            self.env.changed();
        }
        Ok(outcome)
    }

    pub fn uninstall_official(&self, name: &str) -> Result<(), String> {
        let _serial = self.lifecycle.lock();
        if !official::read_receipts(&self.config.data_dir).contains_key(name) {
            return Err(format!("{name} {NOT_OURS}"));
        }
        self.disable_locked(name);
        self.unlink_programs(name, true);
        let folder = self.official_root().join(name);
        if std::fs::symlink_metadata(&folder).is_ok() {
            let trash = folder.with_file_name(format!(
                ".{name}.removing-{}",
                uuid::Uuid::new_v4().simple()
            ));
            if let Err(error) = std::fs::rename(&folder, &trash) {
                self.discover_locked();
                self.env.changed();
                return Err(format!(
                    "{name}'s folder couldn't be removed ({error}), so it's still installed; try again"
                ));
            }
            crate::plugins::official::discard(&trash);
        }
        let forgot = official::forget_receipt(&self.config.data_dir, name);
        let forgotten = forgot.and_then(|_| self.book.lock().forget(name));
        self.plugins.lock().remove(name);
        self.discover_locked();
        self.env.changed();
        forgotten
    }
}
