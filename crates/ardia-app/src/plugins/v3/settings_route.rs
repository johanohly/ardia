use std::sync::Arc;

use ardia_ui::host::{LinkedProgram, PluginDetail};
use ardia_ui::plugins::model::{PluginRemoval, RemovalIdentity};

use super::Manager;
use crate::plugins::PluginService;

pub trait LegacyPlugins {
    fn detail(&self, name: &str) -> Option<PluginDetail>;
    fn removal_identity(&self, name: &str) -> Option<RemovalIdentity>;
    fn remove_confirmed(&self, name: &str, confirmed: &RemovalIdentity) -> PluginRemoval;
    fn linked_programs(&self, name: &str) -> Vec<LinkedProgram>;
}

impl LegacyPlugins for PluginService {
    fn detail(&self, name: &str) -> Option<PluginDetail> {
        self.settings_detail(name)
    }

    fn removal_identity(&self, name: &str) -> Option<RemovalIdentity> {
        PluginService::removal_identity(self, name)
    }

    fn remove_confirmed(&self, name: &str, confirmed: &RemovalIdentity) -> PluginRemoval {
        PluginService::remove_confirmed(self, name, confirmed)
    }

    fn linked_programs(&self, name: &str) -> Vec<LinkedProgram> {
        PluginService::linked_programs(self, name)
    }
}

pub struct Route<'a> {
    pub v3: Option<&'a Arc<Manager>>,
    pub legacy: Option<&'a dyn LegacyPlugins>,
}

impl Route<'_> {
    fn owner(&self, name: &str) -> Option<&Arc<Manager>> {
        self.v3.filter(|manager| manager.owns_official(name))
    }

    pub fn detail(&self, name: &str) -> Option<PluginDetail> {
        match self.owner(name) {
            Some(manager) => manager.official_detail(name),
            None => self.legacy?.detail(name),
        }
    }

    pub fn removal_identity(&self, name: &str) -> Option<RemovalIdentity> {
        match self.owner(name) {
            Some(manager) => manager.removal_identity(name),
            None => self.legacy?.removal_identity(name),
        }
    }

    pub fn remove(&self, name: &str, confirmed: &RemovalIdentity) -> PluginRemoval {
        let Some(manager) = self.owner(name) else {
            return self
                .legacy
                .map(|legacy| legacy.remove_confirmed(name, confirmed))
                .unwrap_or_default();
        };
        let removal = manager.remove_confirmed_official(name, confirmed);
        if !removal.removed {
            return removal;
        }
        let Some((legacy, identity)) = self
            .legacy
            .and_then(|legacy| Some((legacy, legacy.removal_identity(name)?)))
            .filter(|(_, identity)| identity.official)
        else {
            return removal;
        };
        let leftover = legacy.remove_confirmed(name, &identity);
        PluginRemoval {
            removed: true,
            reason: leftover.reason.filter(|_| !leftover.removed),
        }
    }

    pub fn linked_programs(&self, name: &str) -> Vec<LinkedProgram> {
        match self.owner(name) {
            Some(manager) => manager.linked_programs(name),
            None => self
                .legacy
                .map(|legacy| legacy.linked_programs(name))
                .unwrap_or_default(),
        }
    }
}
