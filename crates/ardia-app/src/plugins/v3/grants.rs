use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ardia_ui::plugins::disclosure::{AccessItem, AccessToggle, Blast, ToggleState};
use serde::{Deserialize, Serialize};

use super::manifest::ManifestV3;

pub const GRANTS_FOLDER: &str = "PluginsV3";
pub const GRANTS_FILE: &str = "grants.json";
pub const MAX_GRANTS_BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Grants {
    pub approved: String,
    pub enabled: bool,
    pub private_windows: bool,
    pub subprocesses: bool,
    pub ui_overrides: bool,
    pub window_root: bool,
    pub tab_viewport: bool,
    pub webview_origins: bool,
}

impl Grants {
    pub fn get(&self, toggle: AccessToggle) -> bool {
        match toggle {
            AccessToggle::Enabled => self.enabled,
            AccessToggle::PrivateWindows => self.private_windows,
            AccessToggle::Subprocesses => self.subprocesses,
            AccessToggle::UiOverrides => self.ui_overrides,
            AccessToggle::WindowRoot => self.window_root,
            AccessToggle::TabViewport => self.tab_viewport,
            AccessToggle::WebViewOrigins => self.webview_origins,
        }
    }

    fn set(&mut self, toggle: AccessToggle, on: bool) {
        match toggle {
            AccessToggle::Enabled => self.enabled = on,
            AccessToggle::PrivateWindows => self.private_windows = on,
            AccessToggle::Subprocesses => self.subprocesses = on,
            AccessToggle::UiOverrides => self.ui_overrides = on,
            AccessToggle::WindowRoot => self.window_root = on,
            AccessToggle::TabViewport => self.tab_viewport = on,
            AccessToggle::WebViewOrigins => self.webview_origins = on,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Effective {
    pub enabled: bool,
    pub private_windows: bool,
    pub subprocesses: bool,
    pub ui_overrides: bool,
    pub window_root: bool,
    pub tab_viewport: bool,
    pub webview_origins: bool,
}

pub fn available(manifest: &ManifestV3, toggle: AccessToggle) -> bool {
    let caps = &manifest.capabilities;
    match toggle {
        AccessToggle::Enabled => true,
        AccessToggle::PrivateWindows => caps.private_windows,
        AccessToggle::Subprocesses => caps.process.is_some(),
        AccessToggle::UiOverrides => manifest.needs_ui_overrides(),
        AccessToggle::WindowRoot => caps.window_root,
        AccessToggle::TabViewport => caps.tab_viewport,
        AccessToggle::WebViewOrigins => !caps.webview.is_empty(),
    }
}

pub fn effective(manifest: &ManifestV3, grants: &Grants) -> Effective {
    let approved = grants.approved == manifest.capability_hash();
    let on = |toggle: AccessToggle| approved && available(manifest, toggle) && grants.get(toggle);
    Effective {
        enabled: approved && grants.enabled,
        private_windows: on(AccessToggle::PrivateWindows),
        subprocesses: on(AccessToggle::Subprocesses),
        ui_overrides: on(AccessToggle::UiOverrides),
        window_root: on(AccessToggle::WindowRoot),
        tab_viewport: on(AccessToggle::TabViewport),
        webview_origins: on(AccessToggle::WebViewOrigins),
    }
}

pub fn needs_review(manifest: &ManifestV3, grants: Option<&Grants>) -> bool {
    grants.is_some_and(|grants| {
        !grants.approved.is_empty() && grants.approved != manifest.capability_hash()
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    version: u32,
    plugins: BTreeMap<String, Grants>,
}

pub struct GrantBook {
    path: Option<PathBuf>,
    plugins: BTreeMap<String, Grants>,
}

impl GrantBook {
    pub fn in_memory() -> Self {
        GrantBook {
            path: None,
            plugins: BTreeMap::new(),
        }
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(GRANTS_FOLDER).join(GRANTS_FILE);
        let plugins = crate::plugins::folders::read_regular_capped(&path, MAX_GRANTS_BYTES)
            .ok()
            .and_then(|text| serde_json::from_str::<Stored>(&text).ok())
            .map(|stored| stored.plugins)
            .unwrap_or_default()
            .into_iter()
            .filter(|(id, _)| super::manifest::valid_id(id))
            .collect();
        GrantBook {
            path: Some(path),
            plugins,
        }
    }

    pub fn get(&self, id: &str) -> Option<&Grants> {
        self.plugins.get(id)
    }

    pub fn set(
        &mut self,
        manifest: &ManifestV3,
        toggle: AccessToggle,
        on: bool,
    ) -> Result<bool, String> {
        if toggle == AccessToggle::Enabled && !on {
            return self.turn_off(&manifest.id);
        }
        if !available(manifest, toggle) {
            return Ok(false);
        }
        let hash = manifest.capability_hash();
        let mut grants = self.plugins.get(&manifest.id).cloned().unwrap_or_default();
        if toggle == AccessToggle::Enabled {
            if grants.approved != hash {
                let previous = std::mem::take(&mut grants);
                grants.approved = hash;
                let first = previous.approved.is_empty();
                grants.ui_overrides = available(manifest, AccessToggle::UiOverrides)
                    && (first || previous.ui_overrides);
            }
        } else if grants.approved != hash {
            return Ok(false);
        }
        if grants.get(toggle) == on {
            return Ok(false);
        }
        grants.set(toggle, on);
        self.commit(&manifest.id, grants, on)
    }

    pub fn migrate_official_grant(&mut self, manifest: &ManifestV3) -> Result<bool, String> {
        let grants = Grants {
            approved: manifest.capability_hash(),
            enabled: true,
            ..Grants::default()
        };
        if self.plugins.get(&manifest.id) == Some(&grants) {
            return Ok(false);
        }
        self.commit(&manifest.id, grants, true)
    }

    pub fn turn_off(&mut self, id: &str) -> Result<bool, String> {
        let Some(mut grants) = self.plugins.get(id).cloned() else {
            return Ok(false);
        };
        if !grants.enabled {
            return Ok(false);
        }
        grants.enabled = false;
        self.commit(id, grants, false)
    }

    fn commit(&mut self, id: &str, grants: Grants, widens: bool) -> Result<bool, String> {
        let previous = self.plugins.insert(id.to_owned(), grants);
        match self.save() {
            Ok(()) => Ok(true),
            Err(problem) if widens => {
                match previous {
                    Some(previous) => self.plugins.insert(id.to_owned(), previous),
                    None => self.plugins.remove(id),
                };
                Err(problem)
            }
            Err(problem) => Err(problem),
        }
    }

    pub fn forget(&mut self, id: &str) -> Result<(), String> {
        let Some(previous) = self.plugins.remove(id) else {
            return Ok(());
        };
        self.save().inspect_err(|_| {
            self.plugins.insert(id.to_owned(), previous);
        })
    }

    pub fn put_back(&mut self, id: &str, grants: Grants) {
        self.plugins.insert(id.to_owned(), grants);
        if let Err(problem) = self.save() {
            log::warn!(target: "ardia_app::plugins::v3", "{id}'s access couldn't be written back: {problem}");
        }
    }

    fn save(&self) -> Result<(), String> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        let stored = Stored {
            version: 1,
            plugins: self.plugins.clone(),
        };
        let written = serde_json::to_vec_pretty(&stored)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                path.parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| {
                        let staged = path.with_extension("json.tmp");
                        std::fs::write(&staged, bytes).and_then(|()| std::fs::rename(&staged, path))
                    })
            });
        written.map_err(|error| {
            log::warn!(target: "ardia_app::plugins::v3", "couldn't save plugin grants: {error}");
            ardia_telemetry::plugins_v3::failed(ardia_telemetry::plugins_v3::Failure::Grant);
            format!("Ardia couldn't save plugin access ({error}), so the change won't last past a restart")
        })
    }
}

fn detail_items(blast: Blast, details: Option<&Vec<String>>, fallback: &str) -> Vec<AccessItem> {
    match details {
        None => Vec::new(),
        Some(list) if list.is_empty() => vec![AccessItem {
            blast,
            detail: fallback.to_owned(),
        }],
        Some(list) => vec![AccessItem {
            blast,
            detail: format!(
                "Plugin says it uses: {} (granting allows {fallback})",
                list.join(", ")
            ),
        }],
    }
}

pub fn access_items(manifest: &ManifestV3) -> Vec<AccessItem> {
    let caps = &manifest.capabilities;
    let mut items = Vec::new();
    items.extend(detail_items(
        Blast::Subprocesses,
        caps.process.as_ref(),
        "any program",
    ));
    items.extend(detail_items(
        Blast::Filesystem,
        caps.fs.as_ref(),
        "any file",
    ));
    items.extend(detail_items(
        Blast::Network,
        caps.net.as_ref(),
        "any server",
    ));
    if let Some(detail) = super::capabilities::programs_disclosure(&manifest.contributions.programs)
    {
        items.push(AccessItem {
            blast: Blast::Subprocesses,
            detail,
        });
    }
    let mut flagged = |on: bool, blast: Blast, detail: &str| {
        if on {
            items.push(AccessItem {
                blast,
                detail: detail.to_owned(),
            });
        }
    };
    flagged(
        caps.cdp,
        Blast::Cdp,
        "DevTools sessions: page contents, scripts, cookies and site storage on tabs",
    );
    flagged(caps.tabs, Blast::BrowserTabs, "active tab and tab events");
    flagged(
        caps.browser,
        Blast::BrowserTabs,
        "windows, tabs, bookmarks and history",
    );
    flagged(
        caps.chrome,
        Blast::ChromeOverrides,
        "panels and toolbar items",
    );
    flagged(
        manifest.needs_ui_overrides(),
        Blast::ChromeOverrides,
        "wraps or replaces parts of the window",
    );
    flagged(caps.window_root, Blast::ChromeOverrides, "the whole window");
    flagged(
        caps.tab_viewport,
        Blast::ChromeOverrides,
        "live tabs in its panels",
    );
    flagged(caps.shortcuts, Blast::ChromeOverrides, "keyboard shortcuts");
    flagged(caps.secrets, Blast::SecretsClipboard, "its own secrets");
    flagged(caps.clipboard, Blast::SecretsClipboard, "the clipboard");
    for origin in &caps.webview {
        items.push(AccessItem {
            blast: Blast::WebViewOrigins,
            detail: origin.clone(),
        });
    }
    items.extend(page_items(manifest));
    items
}

fn listed(items: &[String], limit: usize) -> String {
    let shown: Vec<&str> = items.iter().take(limit).map(String::as_str).collect();
    match items.len().saturating_sub(limit) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

pub fn page_items(manifest: &ManifestV3) -> Vec<AccessItem> {
    let contributions = &manifest.contributions;
    let mut items = Vec::new();
    if manifest.capabilities.extensions || !contributions.extensions.is_empty() {
        let names: Vec<String> = contributions
            .extensions
            .iter()
            .map(|decl| decl.name.clone())
            .collect();
        items.push(AccessItem {
            blast: Blast::PageScripts,
            detail: if names.is_empty() {
                "installs its own Chrome extensions in your profiles".to_owned()
            } else {
                format!(
                    "installs Chrome extensions in your profiles: {} (removed when turned off; your own extensions are never touched)",
                    listed(&names, 6)
                )
            },
        });
    }
    if let Some(declared) = manifest.capabilities.scripts.as_ref() {
        let mut sites = contributions.page_matches();
        sites.extend(declared.iter().cloned());
        sites.sort();
        sites.dedup();
        items.push(AccessItem {
            blast: Blast::PageScripts,
            detail: if declared.is_empty() {
                "runs scripts and styles on any http(s) site, and talks to them over a private local bridge".to_owned()
            } else {
                format!(
                    "runs scripts and styles on {}, and talks to them over a private local bridge",
                    listed(&sites, 6)
                )
            },
        });
    }
    if !contributions.themes.is_empty() || manifest.capabilities.ui_overrides {
        let sites = contributions.theme_sites();
        items.push(AccessItem {
            blast: Blast::ChromeOverrides,
            detail: if sites.is_empty() {
                "restyles Ardia's colors, glass and corners".to_owned()
            } else {
                format!(
                    "restyles Ardia's colors, glass and corners, with its own look on {}",
                    listed(&sites, 6)
                )
            },
        });
    }
    items
}

pub fn toggles(manifest: &ManifestV3, grants: Option<&Grants>) -> Vec<ToggleState> {
    let empty = Grants::default();
    let grants = grants.unwrap_or(&empty);
    let fresh = grants.approved == manifest.capability_hash();
    AccessToggle::ALL
        .into_iter()
        .map(|toggle| ToggleState {
            toggle,
            on: fresh && grants.get(toggle),
            available: available(manifest, toggle) && (toggle == AccessToggle::Enabled || fresh),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::manifest::parse;
    use super::*;

    fn manifest(caps: &str) -> ManifestV3 {
        parse(&format!(
            r#"{{"manifest":3,"id":"p","name":"P","main":"m.ts","capabilities":{caps}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn root_viewport_and_webview_grants_need_both_a_declaration_and_an_explicit_grant() {
        let declared = manifest(
            r#"{"chrome":true,"windowRoot":true,"tabViewport":true,"webview":["https://example.com"]}"#,
        );
        let mut book = GrantBook::in_memory();
        assert_eq!(
            book.set(&declared, AccessToggle::WindowRoot, true),
            Ok(false),
            "nothing before approval"
        );
        assert_eq!(book.set(&declared, AccessToggle::Enabled, true), Ok(true));
        let now = effective(&declared, book.get("p").unwrap());
        assert!(now.enabled);
        assert!(!now.window_root && !now.tab_viewport && !now.webview_origins);
        assert_eq!(
            book.set(&declared, AccessToggle::WindowRoot, true),
            Ok(true)
        );
        assert_eq!(
            book.set(&declared, AccessToggle::TabViewport, true),
            Ok(true)
        );
        assert_eq!(
            book.set(&declared, AccessToggle::WebViewOrigins, true),
            Ok(true)
        );
        let now = effective(&declared, book.get("p").unwrap());
        assert!(now.window_root && now.tab_viewport && now.webview_origins);

        let undeclared = manifest(r#"{"chrome":true}"#);
        let mut book = GrantBook::in_memory();
        assert_eq!(book.set(&undeclared, AccessToggle::Enabled, true), Ok(true));
        for toggle in [
            AccessToggle::WindowRoot,
            AccessToggle::TabViewport,
            AccessToggle::WebViewOrigins,
        ] {
            assert_eq!(book.set(&undeclared, toggle, true), Ok(false), "{toggle:?}");
        }
        let now = effective(&undeclared, book.get("p").unwrap());
        assert!(!now.window_root && !now.tab_viewport && !now.webview_origins);
    }

    #[test]
    fn grown_capabilities_turn_the_plugin_off_until_reviewed() {
        let first = manifest(r#"{"tabs":true}"#);
        let mut book = GrantBook::in_memory();
        assert_eq!(book.set(&first, AccessToggle::Enabled, true), Ok(true));
        assert!(effective(&first, book.get("p").unwrap()).enabled);
        let grown = manifest(r#"{"tabs":true,"process":["git"]}"#);
        assert!(needs_review(&grown, book.get("p")));
        assert!(!effective(&grown, book.get("p").unwrap()).enabled);
        assert!(toggles(&grown, book.get("p")).iter().all(|state| !state.on));
        assert_eq!(book.set(&grown, AccessToggle::Enabled, true), Ok(true));
        assert!(!needs_review(&grown, book.get("p")));
        assert!(effective(&grown, book.get("p").unwrap()).enabled);
    }

    #[test]
    fn grants_persist_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let declared = manifest(r#"{"process":true,"privateWindows":true}"#);
        let mut book = GrantBook::load(dir.path());
        assert_eq!(book.set(&declared, AccessToggle::Enabled, true), Ok(true));
        let initial = effective(&declared, book.get("p").unwrap());
        assert!(initial.enabled && !initial.subprocesses && !initial.private_windows);
        assert_eq!(
            book.set(&declared, AccessToggle::Subprocesses, true),
            Ok(true)
        );
        assert_eq!(
            book.set(&declared, AccessToggle::PrivateWindows, true),
            Ok(true)
        );
        let again = GrantBook::load(dir.path());
        let now = effective(&declared, again.get("p").unwrap());
        assert!(now.enabled && now.private_windows && now.subprocesses);
    }

    #[test]
    fn a_running_plugin_can_always_be_turned_off_even_after_its_manifest_changed() {
        let first = manifest(r#"{"tabs":true}"#);
        let mut book = GrantBook::in_memory();
        assert_eq!(book.set(&first, AccessToggle::Enabled, true), Ok(true));
        let grown = manifest(r#"{"tabs":true,"process":["git"]}"#);
        assert_eq!(
            book.set(&grown, AccessToggle::PrivateWindows, true),
            Ok(false)
        );
        assert_eq!(book.set(&grown, AccessToggle::Enabled, false), Ok(true));
        assert!(!book.get("p").unwrap().enabled);
        assert_eq!(book.set(&grown, AccessToggle::Enabled, false), Ok(false));
        assert_eq!(book.turn_off("p"), Ok(false));
        assert_eq!(book.turn_off("missing"), Ok(false));
    }

    #[test]
    fn a_grant_that_cant_be_saved_is_reported_and_only_a_revocation_sticks_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let declared = manifest(r#"{"tabs":true}"#);
        let mut book = GrantBook::load(dir.path());
        assert_eq!(book.set(&declared, AccessToggle::Enabled, true), Ok(true));
        let folder = dir.path().join(GRANTS_FOLDER);
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, b"not a folder").unwrap();

        let revoked = book.set(&declared, AccessToggle::Enabled, false);
        assert!(revoked.is_err(), "{revoked:?}");
        assert!(
            !effective(&declared, book.get("p").unwrap()).enabled,
            "turning off holds in memory so the runtime stops"
        );

        let granted = book.set(&declared, AccessToggle::Enabled, true);
        assert!(granted.is_err(), "{granted:?}");
        assert!(
            !book.get("p").unwrap().enabled,
            "a grant that didn't save isn't kept"
        );

        let mut fresh = GrantBook::load(dir.path());
        let other = parse(r#"{"manifest":3,"id":"q","name":"Q","main":"m.ts"}"#).unwrap();
        assert!(fresh.set(&other, AccessToggle::Enabled, true).is_err());
        assert!(
            fresh.get("q").is_none(),
            "an unsaved first approval leaves nothing behind"
        );
        assert!(fresh.forget("q").is_ok());
    }

    #[test]
    fn access_items_cover_every_declared_capability() {
        let declared = manifest(
            r#"{"process":["opencode"],"fs":true,"net":["api.example.com"],"cdp":true,"tabs":true,"secrets":true,"clipboard":true,"webview":["https://*.example.com"]}"#,
        );
        let blasts: std::collections::BTreeSet<Blast> = access_items(&declared)
            .into_iter()
            .map(|item| item.blast)
            .collect();
        for blast in [
            Blast::Subprocesses,
            Blast::Filesystem,
            Blast::Network,
            Blast::Cdp,
            Blast::BrowserTabs,
            Blast::WebViewOrigins,
            Blast::SecretsClipboard,
        ] {
            assert!(blasts.contains(&blast), "{blast:?}");
        }
    }
}
