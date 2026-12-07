use std::path::{Path, PathBuf};
use std::sync::Arc;

use ardia_shell::HostModule;

use super::super::host::{self, PluginCtx};
use super::super::migrate::{self, Migration};
use super::super::official::{self, Installed, NOT_IN_CATALOG, Package};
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
        self.programs.link(Request {
            id: id.to_owned(),
            dir,
            manifest,
            official,
        })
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
        let manifest = self
            .manifest(name)
            .ok_or_else(|| format!("there's no manifest 3 {name} plugin"))?;
        let verified = self.is_verified_official(name);
        let approved = migrate::legacy_approved(&self.config.data_dir, name);
        let outcome = {
            let mut book = self.book.lock();
            migrate::carry_over(&mut book, &manifest, verified, approved)?
        };
        if outcome == Migration::Migrated {
            self.enable_locked(name)?;
            self.env.changed();
        }
        Ok(outcome)
    }

    pub fn uninstall_official(&self, name: &str) -> Result<(), String> {
        let receipts = official::read_receipts(&self.config.data_dir);
        if !receipts.contains_key(name) {
            return Err(format!("{name} isn't an official plugin Ardia installed"));
        }
        let _serial = self.lifecycle.lock();
        self.disable_locked(name);
        self.unlink_programs(name, true);
        let folder = self.official_root().join(name);
        if std::fs::symlink_metadata(&folder).is_ok() {
            crate::plugins::official::discard(&folder);
        }
        official::forget_receipt(&self.config.data_dir, name)?;
        let forgotten = self.book.lock().forget(name);
        self.plugins.lock().remove(name);
        self.discover_locked();
        self.env.changed();
        forgotten
    }
}
