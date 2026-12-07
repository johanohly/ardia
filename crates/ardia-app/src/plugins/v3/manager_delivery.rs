use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ardia_ui::plugins::model::{PluginRemoval, RemovalIdentity};

use super::super::migrate::{self, Migration};
use super::super::official::{self, Installed, NOT_IN_CATALOG, NOT_OURS, Package};
use super::Manager;
use crate::plugins::folders::PinEntry;
use crate::plugins::official::{CANCELLED, Download, Limits};

impl Manager {
    fn package<'a>(
        &'a self,
        entry: &'a PinEntry,
        root: &'a Path,
        cancel: Arc<AtomicBool>,
    ) -> Package<'a> {
        Package {
            data_dir: &self.config.data_dir,
            root,
            entry,
            limits: Limits::default(),
            cancel,
        }
    }

    fn begin_official_install(&self, name: &str) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.official_installs
            .lock()
            .insert(name.to_owned(), Arc::clone(&cancel));
        cancel
    }

    fn end_official_install(&self, name: &str, cancel: &Arc<AtomicBool>) {
        let mut installs = self.official_installs.lock();
        if installs
            .get(name)
            .is_some_and(|held| Arc::ptr_eq(held, cancel))
        {
            installs.remove(name);
        }
    }

    pub fn cancel_official_install(&self, name: &str) -> bool {
        let installs = self.official_installs.lock();
        let Some(cancel) = installs.get(name) else {
            return false;
        };
        cancel.store(true, Ordering::Release);
        true
    }

    pub fn installing_official(&self, name: &str) -> bool {
        self.official_installs.lock().contains_key(name)
    }

    pub fn install_official_archive(
        self: &Arc<Self>,
        name: &str,
        archive: &Path,
    ) -> Result<Installed, String> {
        let cancel = self.begin_official_install(name);
        let installed = self.install_archive_cancellable(name, archive, Arc::clone(&cancel));
        self.end_official_install(name, &cancel);
        installed
    }

    fn install_archive_cancellable(
        self: &Arc<Self>,
        name: &str,
        archive: &Path,
        cancel: Arc<AtomicBool>,
    ) -> Result<Installed, String> {
        let catalog = self.official_catalog();
        let entry = official::entry(&catalog, name).ok_or(NOT_IN_CATALOG)?;
        let root = self.official_root();
        let _serial = self.lifecycle.lock();
        if cancel.load(Ordering::Acquire) {
            return Err(CANCELLED.to_owned());
        }
        self.stop_locked(name, false);
        let installed = official::install_archive(&self.package(entry, &root, cancel), archive);
        if installed.as_ref().err().map(String::as_str) == Some(CANCELLED) {
            ardia_telemetry::counts::count("plugin_v3_official_cancelled");
        }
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
        let cancel = self.begin_official_install(name);
        let installed = self.download_and_install(name, transport, Arc::clone(&cancel));
        self.end_official_install(name, &cancel);
        installed
    }

    fn download_and_install(
        self: &Arc<Self>,
        name: &str,
        transport: &dyn Download,
        cancel: Arc<AtomicBool>,
    ) -> Result<Installed, String> {
        let catalog = self.official_catalog();
        let entry = official::entry(&catalog, name).ok_or(NOT_IN_CATALOG)?;
        let root = self.official_root();
        let downloaded =
            official::download(&self.package(entry, &root, Arc::clone(&cancel)), transport)
                .inspect_err(|problem| {
                    if problem == CANCELLED {
                        ardia_telemetry::counts::count("plugin_v3_official_cancelled");
                    }
                })?;
        self.install_archive_cancellable(name, &downloaded.archive, cancel)
    }

    pub fn update_official(
        self: &Arc<Self>,
        name: &str,
        transport: &dyn Download,
    ) -> Result<Option<Installed>, String> {
        let receipts = official::read_receipts(&self.config.data_dir);
        if official::up_to_date(&self.official_catalog(), &receipts, name) && self.intact(name) {
            return Ok(None);
        }
        self.install_official(name, transport).map(Some)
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

    pub fn remove_confirmed_official(
        self: &Arc<Self>,
        name: &str,
        confirmed: &RemovalIdentity,
    ) -> PluginRemoval {
        if self.removal_identity(name).as_ref() != Some(confirmed) {
            return PluginRemoval {
                removed: false,
                reason: Some("It changed while you were deciding. Try again.".into()),
            };
        }
        match self.uninstall_official(name) {
            Ok(()) => PluginRemoval {
                removed: true,
                reason: None,
            },
            Err(problem) => PluginRemoval {
                removed: false,
                reason: Some(problem),
            },
        }
    }

    pub fn uninstall_official(self: &Arc<Self>, name: &str) -> Result<(), String> {
        let _serial = self.lifecycle.lock();
        if !official::read_receipts(&self.config.data_dir).contains_key(name) {
            return Err(format!("{name} {NOT_OURS}"));
        }
        let wanted = self
            .effective(name)
            .is_some_and(|effective| effective.enabled);
        self.disable_locked(name);
        let folder = self.official_root().join(name);
        let put_back = |parked: Option<&Path>| {
            if let Some(parked) = parked {
                let _ = std::fs::rename(parked, &folder);
            }
            self.discover_locked();
            if wanted && let Err(problem) = self.start_or_retire(name) {
                log::warn!(target: "ardia_app::plugins::v3", "{name} didn't start again after its removal failed: {problem}");
            }
            self.env.changed();
        };
        let parked = match std::fs::symlink_metadata(&folder) {
            Ok(_) => {
                let trash = folder.with_file_name(format!(
                    ".{name}.removing-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                if let Err(error) = std::fs::rename(&folder, &trash) {
                    put_back(None);
                    return Err(format!(
                        "{name}'s folder couldn't be removed ({error}), so it's still installed; try again"
                    ));
                }
                Some(trash)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                put_back(None);
                return Err(format!(
                    "{name}'s folder couldn't be checked ({error}), so it's still installed; try again"
                ));
            }
        };
        let kept_grant = self.book.lock().get(name).cloned();
        let forgot = self.book.lock().forget(name);
        if let Err(problem) = forgot {
            put_back(parked.as_deref());
            return Err(problem);
        }
        if let Err(problem) = official::forget_receipt(&self.config.data_dir, name) {
            if let Some(grants) = kept_grant {
                self.book.lock().put_back(name, grants);
            }
            put_back(parked.as_deref());
            return Err(problem);
        }
        if let Some(parked) = parked {
            crate::plugins::official::discard(&parked);
        }
        self.unlink_programs(name, true);
        self.plugins.lock().remove(name);
        self.discover_locked();
        self.env.changed();
        Ok(())
    }
}
