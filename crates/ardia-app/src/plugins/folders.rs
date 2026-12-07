use std::path::{Path, PathBuf};

use serde_json::Value;

use super::beneath::Folder;
use super::manifest::{MANIFEST_FILE, ManifestRead, is_name, read_manifest};
use super::records::approval_hash;

pub const MAX_PLUGINS: usize = 64;
pub const OFFICIAL_FOLDER: &str = "OfficialPlugins";
pub const DATA_FOLDER: &str = "PluginData";
pub const OFFICIAL_PREFIX: &str = "official-";
pub const BUNDLED_FOLDER_ID: &str = "bundled";
pub(crate) const MANIFEST_LIMIT: u64 = 256 * 1024;
const PIN_TEXT: &str = include_str!("../../../../apps/browser/official-plugins.json");
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const PLATFORM_ARTIFACT: &str = "macos-arm64";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub const PLATFORM_ARTIFACT: &str = "macos-x64";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const PLATFORM_ARTIFACT: &str = "linux-x64";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const PLATFORM_ARTIFACT: &str = "linux-arm64";
#[cfg(all(windows, target_arch = "x86_64"))]
pub const PLATFORM_ARTIFACT: &str = "windows-x64";
#[cfg(all(windows, target_arch = "aarch64"))]
pub const PLATFORM_ARTIFACT: &str = "windows-arm64";
const TRUSTED_HISTORY: [&str; 3] = [
    "076c2139d35b59acc826ea4db8dbce4526f6406bc8e3b2ef5de440d0d28be022",
    "5f6442242c0a7d42d9ec592c599a167faa3675dbbc18999ef2cf34fc2336339e",
    "ca438f2159460804a8e8f1eef50cfb6a3d0149ada247cc463b04586df39feadb",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinEntry {
    pub name: String,
    pub title: String,
    pub icon: String,
    pub version: String,
    pub sha256: String,
    pub trusted: Vec<String>,
    pub preselected: bool,
    pub blurb: String,
    pub file: Option<String>,
    pub url: Option<String>,
    pub reserved_programs: Vec<String>,
    pub example: Option<String>,
    pub legacy_install: Option<super::legacy_install::LegacySpec>,
    pub v3: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComingSoonEntry {
    pub name: String,
    pub title: String,
    pub blurb: String,
    pub icon: String,
    pub experiment: String,
}

pub const SWITCHES_ENV: &str = "ARDIA_SWITCHES";

pub fn switch_value(text: &str, name: &str) -> Option<bool> {
    text.split(',').find_map(|piece| {
        let (key, value) = piece.split_once('=')?;
        if key.trim() != name {
            return None;
        }
        match value.trim() {
            "on" | "1" | "true" => Some(true),
            "off" | "0" | "false" => Some(false),
            _ => None,
        }
    })
}

pub fn experiment_on(name: &str) -> bool {
    std::env::var(SWITCHES_ENV)
        .ok()
        .and_then(|text| switch_value(&text, name))
        .unwrap_or(false)
}

fn short_text(value: Option<&Value>, max: usize) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && t.chars().count() <= max && !t.chars().any(char::is_control))
        .map(str::to_owned)
}

pub fn parse_coming_soon(text: &str) -> Vec<ComingSoonEntry> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    doc.get("comingSoon")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str().filter(|n| is_name(n))?;
            Some(ComingSoonEntry {
                name: name.to_owned(),
                title: short_text(entry.get("title"), 80).unwrap_or_else(|| name.to_owned()),
                blurb: short_text(entry.get("blurb"), 300).unwrap_or_default(),
                icon: short_text(entry.get("icon"), 80).unwrap_or_else(|| "puzzlepiece".to_owned()),
                experiment: short_text(entry.get("experiment"), 80)?,
            })
        })
        .collect()
}

pub fn bundled_coming_soon() -> Vec<ComingSoonEntry> {
    parse_coming_soon(PIN_TEXT)
}

impl PinEntry {
    pub fn trusts(&self, sha: &str) -> bool {
        sha == self.sha256 || self.trusted.iter().any(|t| t == sha)
    }
}

fn is_sha(text: &str) -> bool {
    text.len() == 64
        && text
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

pub fn parse_pin(text: &str) -> Vec<PinEntry> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(plugins) = doc.get("plugins").and_then(Value::as_array) else {
        return Vec::new();
    };
    plugins
        .iter()
        .filter_map(|plugin| {
            let name = plugin.get("name")?.as_str().filter(|n| is_name(n))?;
            let artifact = plugin.get("artifacts")?.get(PLATFORM_ARTIFACT)?;
            let sha = artifact.get("sha256")?.as_str().filter(|s| is_sha(s))?;
            let file = artifact
                .get("file")
                .and_then(Value::as_str)
                .filter(|f| is_component(f))
                .map(str::to_owned);
            let url = plugin
                .get("release")
                .and_then(Value::as_str)
                .zip(file.as_deref())
                .map(|(release, file)| format!("{}/{file}", release.trim_end_matches('/')))
                .filter(|u| {
                    url::Url::parse(u).is_ok_and(|u| {
                        u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty())
                    })
                });
            let mut trusted: Vec<String> = plugin
                .get("trusted")
                .and_then(|t| t.get("artifacts"))
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|s| s.as_str().filter(|s| is_sha(s)).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if name == "cli" {
                trusted.extend(TRUSTED_HISTORY.iter().map(|s| (*s).to_owned()));
            }
            let reserved_programs: Vec<String> = plugin
                .get("reservedPrograms")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .filter(|p| is_name(p))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let legacy_install = plugin
                .get("legacyInstall")
                .and_then(|spec| super::legacy_install::parse_spec(spec, &reserved_programs));
            Some(PinEntry {
                name: name.to_owned(),
                title: plugin
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_owned(),
                icon: plugin
                    .get("icon")
                    .and_then(Value::as_str)
                    .unwrap_or("puzzlepiece")
                    .to_owned(),
                version: plugin
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                sha256: sha.to_owned(),
                trusted,
                preselected: plugin.get("preselected") == Some(&Value::Bool(true)),
                blurb: plugin
                    .get("blurb")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                url,
                file,
                example: short_text(plugin.get("example"), 200),
                reserved_programs,
                legacy_install,
                v3: plugin.get("manifest").and_then(Value::as_i64) == Some(3),
            })
        })
        .collect()
}

fn is_component(text: &str) -> bool {
    !text.is_empty()
        && text != "."
        && text != ".."
        && text.len() <= 255
        && !text.contains('/')
        && !text.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

pub fn bundled_pin() -> Vec<PinEntry> {
    parse_pin(PIN_TEXT)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Listing {
    pub name: String,
    pub folder: PathBuf,
    pub folder_id: String,
    pub identity: Option<String>,
    pub official: bool,
    pub legacy: bool,
    pub ignores_user_folder: bool,
    pub text: Option<String>,
    pub read: ManifestRead,
    pub hash: Option<String>,
    pub legacy_hash: Option<String>,
    pub status: String,
}

#[derive(Clone, Debug)]
pub struct PluginFolders {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub pin: Vec<PinEntry>,
}

pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let named = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let named = std::env::var_os("HOME");
    named
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(account_home)
}

#[cfg(unix)]
pub fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let mut buffer = vec![0u8; 16 << 10];
    let status = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes()));
    path.is_absolute().then_some(path)
}

#[cfg(windows)]
pub fn account_home() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut length = 0u32;
    unsafe { GetUserProfileDirectoryW(token, std::ptr::null_mut(), &mut length) };
    let mut buffer = vec![0u16; length as usize];
    let read = length > 0
        && unsafe { GetUserProfileDirectoryW(token, buffer.as_mut_ptr(), &mut length) } != 0;
    unsafe { CloseHandle(token) };
    if !read {
        return None;
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..end]));
    path.is_absolute().then_some(path)
}

#[cfg(not(any(unix, windows)))]
pub fn account_home() -> Option<PathBuf> {
    None
}

pub fn config_dir_for(data_dir: &Path, scratch: bool, home: Option<&Path>) -> PathBuf {
    if scratch {
        return data_dir.join("config");
    }
    home.map_or_else(
        || data_dir.join("config"),
        |home| home.join(".config/ardia"),
    )
}

#[cfg(unix)]
pub fn folder_id(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_dir()
        .then(|| format!("{}:{}", meta.dev(), meta.ino()))
}

#[cfg(unix)]
pub fn folder_identity(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_dir()
        .then(|| format!("{}:{}", meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub fn folder_identity(path: &Path) -> Option<String> {
    super::beneath::Folder::open_read_only(path).ok()?.id().ok()
}

#[cfg(windows)]
pub fn folder_id(path: &Path) -> Option<String> {
    super::beneath::Folder::open_chosen(path).ok()?.id().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadProblem {
    Missing,
    Unreadable,
    TooLarge,
}

impl ReadProblem {
    fn word(self) -> &'static str {
        match self {
            ReadProblem::Missing => "missing",
            ReadProblem::Unreadable => "unreadable",
            ReadProblem::TooLarge => "tooLarge",
        }
    }
}

pub fn read_regular_capped(path: &Path, limit: u64) -> Result<String, ReadProblem> {
    use crate::fs_modes::OpenFlags;
    use std::io::Read;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open_flags(crate::fs_modes::NO_WAIT | crate::fs_modes::NO_FOLLOW)
        .open(path)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ReadProblem::Missing,
            _ => ReadProblem::Unreadable,
        })?;
    let meta = file.metadata().map_err(|_| ReadProblem::Unreadable)?;
    if !meta.is_file() {
        return Err(ReadProblem::Unreadable);
    }
    if meta.len() > limit {
        return Err(ReadProblem::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ReadProblem::Unreadable)?;
    if bytes.len() as u64 > limit {
        return Err(ReadProblem::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| ReadProblem::Unreadable)
}

fn manifest_in(opened: Option<&Folder>) -> (String, Option<String>) {
    let read = match opened {
        None => Err(ReadProblem::Missing),
        Some(opened) => match opened.read_bounded(MANIFEST_FILE, MANIFEST_LIMIT as usize) {
            Ok(Some(bytes)) => String::from_utf8(bytes).map_err(|_| ReadProblem::Unreadable),
            Ok(None) => Err(ReadProblem::Missing),
            Err(error) if error.kind() == std::io::ErrorKind::FileTooLarge => {
                Err(ReadProblem::TooLarge)
            }
            Err(_) => Err(ReadProblem::Unreadable),
        },
    };
    match read {
        Ok(text) => ("ok".into(), Some(text)),
        Err(problem) => (problem.word().into(), None),
    }
}

pub const APP_VERSION: &str = crate::cli::APP_VERSION;
const APPROVED_SETTINGS: [&str; 2] = ["omniboxProviders", "launchActions"];

const UNHEARD_EVENTS: &[&str] = &[
    "notification.shown",
    "permission.prompted",
    "password.prompted",
    "menu.opened",
];

const UNTABBED_EVENTS: &[&str] = &[
    "settings.changed",
    "app.launched",
    "app.quitting",
    "app.activated",
    "app.deactivated",
    "system.sleep",
    "system.wake",
    "user.idle",
    "user.active",
];

pub fn app_problems(manifest: &super::manifest::PluginManifest, app_version: &str) -> Vec<String> {
    let within = if manifest.declared_manifest < 2 {
        ""
    } else {
        "contributes."
    };
    let mut problems: Vec<String> = APPROVED_SETTINGS
        .iter()
        .filter(|key| manifest.contributes.settings.defaults.contains_key(**key))
        .map(|key| {
            format!(
                "{MANIFEST_FILE}: {within}settings.defaults: {key} needs its own approval in Settings, so a plugin can't set it"
            )
        })
        .collect();
    for (index, name) in manifest.contributes.hooks.iter().enumerate() {
        let decides = super::service::is_decide_event(name);
        let heard = crate::control_events::EVENTS.contains(&name.as_str())
            && !UNHEARD_EVENTS.contains(&name.as_str());
        if !decides && !heard {
            problems.push(format!(
                "{MANIFEST_FILE}: {within}hooks[{index}]: {name} isn't an event plugins can receive"
            ));
        } else if (decides || !UNTABBED_EVENTS.contains(&name.as_str()))
            && manifest.permissions.tabs.is_none()
        {
            problems.push(format!(
                "{MANIFEST_FILE}: {within}hooks[{index}]: {name} needs the tabs permission"
            ));
        }
    }
    if let Some(requires) = &manifest.requires
        && !app_version.is_empty()
        && ardia_state::ntp_extras::compare_release_versions(app_version, requires)
            .is_some_and(std::cmp::Ordering::is_lt)
    {
        problems.push(format!(
            "{MANIFEST_FILE}: needs Ardia {requires} or later (this is {app_version})"
        ));
    }
    problems
}

fn listing(
    name: &str,
    folder: PathBuf,
    opened: Option<&Folder>,
    folder_id: String,
    official: bool,
    legacy: bool,
) -> Listing {
    let (status, text) = manifest_in(opened);
    let read = match &text {
        Some(text) => read_manifest(text),
        None => ManifestRead {
            manifest: None,
            problems: vec![format!("{MANIFEST_FILE} is {status}")],
            newer: false,
        },
    };
    let read = match read.manifest.as_ref() {
        Some(m) if m.name != name => ManifestRead {
            manifest: None,
            problems: vec![format!(
                "{MANIFEST_FILE}: name must be {name}, the folder's name"
            )],
            newer: false,
        },
        Some(m) => match app_problems(m, &crate::cli::current_app_version()) {
            problems if problems.is_empty() => read,
            problems => ManifestRead {
                manifest: None,
                problems,
                newer: false,
            },
        },
        None => read,
    };
    let hash = text.as_deref().map(|text| approval_hash(text, &folder_id));
    let identity = opened.and_then(|opened| opened.id().ok());
    Listing {
        name: name.to_owned(),
        folder,
        folder_id,
        identity,
        official,
        legacy,
        ignores_user_folder: false,
        text,
        read,
        hash,
        legacy_hash: None,
        status,
    }
}

fn official_copy_listing(
    name: &str,
    folder: PathBuf,
    opened: Option<&Folder>,
    sha: &str,
    legacy: bool,
) -> Listing {
    let mut found = listing(
        name,
        folder,
        opened,
        format!("{OFFICIAL_PREFIX}{sha}"),
        true,
        legacy,
    );
    found.legacy_hash = found
        .text
        .as_deref()
        .map(|text| approval_hash(text, BUNDLED_FOLDER_ID));
    if found.read.manifest.as_ref().is_some_and(|m| !m.official) {
        found.read = ManifestRead {
            manifest: None,
            problems: vec![format!(
                "{MANIFEST_FILE}: official must be true for an official plugin"
            )],
            newer: false,
        };
    }
    found
}

impl PluginFolders {
    pub fn new(data_dir: PathBuf, config_dir: PathBuf) -> Self {
        PluginFolders {
            data_dir,
            config_dir,
            pin: bundled_pin(),
        }
    }

    pub fn user_root(&self) -> PathBuf {
        self.config_dir.join("plugins")
    }

    pub fn official_root(&self) -> PathBuf {
        self.data_dir.join(OFFICIAL_FOLDER)
    }

    pub fn data_folder(&self, name: &str) -> Option<PathBuf> {
        if !is_name(name) {
            return None;
        }
        let folder = self.data_dir.join(DATA_FOLDER).join(name);
        std::fs::create_dir_all(folder.join("home")).ok()?;
        std::fs::create_dir_all(folder.join("tmp")).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
        }
        Some(folder)
    }

    fn official_listing(&self, entry: &PinEntry) -> Option<Listing> {
        let store = super::official::Store::new(self.official_root());
        let sha = store.active_sha(&entry.name)?;
        if !entry.trusts(&sha) {
            return None;
        }
        let copy = store.verified_copy(&entry.name, &sha, false).ok()?;
        Some(official_copy_listing(
            &entry.name,
            copy.path,
            Some(&copy.folder),
            &sha,
            sha != entry.sha256,
        ))
    }

    pub fn candidate_listing(&self, entry: &PinEntry, sha: &str) -> Listing {
        let folder = self.official_root().join(&entry.name).join(sha);
        let opened = Folder::open(&folder).ok();
        official_copy_listing(&entry.name, folder, opened.as_ref(), sha, false)
    }

    pub fn trusted_baseline(
        &self,
        entry: &PinEntry,
        approved: &str,
        exclude_sha: Option<&str>,
    ) -> Option<Listing> {
        let store = super::official::Store::new(self.official_root());
        entry
            .trusted
            .iter()
            .chain(std::iter::once(&entry.sha256))
            .filter(|sha| is_sha(sha) && exclude_sha != Some(sha.as_str()))
            .find_map(|sha| {
                let copy = store.verified_copy(&entry.name, sha, false).ok()?;
                let found = official_copy_listing(
                    &entry.name,
                    copy.path,
                    Some(&copy.folder),
                    sha,
                    sha != &entry.sha256,
                );
                let matches = found.hash.as_deref() == Some(approved)
                    || found.legacy_hash.as_deref() == Some(approved);
                (matches && found.read.manifest.is_some() && found.read.problems.is_empty())
                    .then_some(found)
            })
    }

    pub fn list(&self) -> Vec<Listing> {
        let mut user: Vec<String> = std::fs::read_dir(self.user_root())
            .map(|dir| {
                dir.filter_map(Result::ok)
                    .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                    .filter(|n| is_name(n))
                    .collect()
            })
            .unwrap_or_default();
        user.sort();
        let official: Vec<Listing> = self
            .pin
            .iter()
            .filter_map(|e| self.official_listing(e))
            .collect();
        let mut out: Vec<Listing> = Vec::new();
        for mut found in official {
            found.ignores_user_folder = user.contains(&found.name);
            out.push(found);
        }
        for name in user {
            if out.len() >= MAX_PLUGINS {
                break;
            }
            if out.iter().any(|l| l.name == name) {
                continue;
            }
            let folder = self.user_root().join(&name);
            if super::v3::discovery::is_v3_folder(&folder) {
                continue;
            }
            let canonical = std::fs::canonicalize(&folder).unwrap_or(folder);
            let Ok(opened) = Folder::open_read_only(&canonical) else {
                continue;
            };
            let Ok(id) = opened.id() else {
                continue;
            };
            out.push(listing(&name, canonical, Some(&opened), id, false, false));
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    fn verified_official(
        &self,
        listing: &Listing,
        launching: bool,
    ) -> Result<super::official::VerifiedCopy, String> {
        let sha =
            super::official::sha_of_folder_id(&listing.folder_id).ok_or("its folder is gone")?;
        let store = super::official::Store::new(self.official_root());
        let copy = if launching {
            store.launch_copy(&listing.name, sha)
        } else {
            store.verified_copy(&listing.name, sha, false)
        }
        .map_err(|problem| match problem {
            super::official::CopyProblem::Gone => "its folder is gone",
            _ => {
                if launching {
                    ardia_telemetry::counts::count("plugin_official_launches_mismatched");
                }
                "it changed since you approved it"
            }
        })?;
        if copy.path != listing.folder {
            return Err("its folder was replaced".into());
        }
        Ok(copy)
    }

    fn approved_in(listing: &Listing, opened: &Folder, approved: &str) -> Result<(), String> {
        let id = opened.id().map_err(|_| "its folder is gone")?;
        let same = listing.identity.as_deref() == Some(id.as_str())
            && (listing.official || listing.folder_id == id);
        if !same {
            return Err("its folder was replaced".into());
        }
        let (_, text) = manifest_in(Some(opened));
        let text = text.ok_or("its plugin.json can't be read")?;
        if approval_hash(&text, &listing.folder_id) != approved {
            return Err("it changed since you approved it".into());
        }
        Ok(())
    }

    pub fn approved_folder(&self, listing: &Listing, approved: &str) -> Result<PathBuf, String> {
        let opened = if listing.official {
            self.verified_official(listing, false)?.folder
        } else {
            Folder::open_read_only(&listing.folder).map_err(|_| "its folder is gone")?
        };
        Self::approved_in(listing, &opened, approved)?;
        Ok(listing.folder.clone())
    }

    pub fn approved_official_file(
        &self,
        listing: &Listing,
        approved: &str,
        relative: &str,
        limit: usize,
    ) -> Result<super::official::PinnedRead, String> {
        let consent = ardia_telemetry::counts::consent_in_scope();
        let sha =
            super::official::sha_of_folder_id(&listing.folder_id).ok_or("its folder is gone")?;
        let copy = super::official::Store::new(self.official_root())
            .pinned_copy(&listing.name, sha)
            .map_err(|problem| match problem {
                super::official::CopyProblem::Gone => "its folder is gone",
                _ => "it changed since you approved it",
            })?;
        if copy.path != listing.folder {
            return Err("its folder was replaced".into());
        }
        Self::approved_in(listing, &copy.folder, approved)?;
        let read = copy.pinned.read(&copy.folder, relative, limit);
        if read == super::official::PinnedRead::Mismatched {
            ardia_telemetry::counts::add_for(consent.as_ref(), "plugin_theme_files_mismatched", 1);
        }
        Ok(read)
    }

    pub fn launch_folder(
        &self,
        listing: &Listing,
        approved: &str,
    ) -> Result<
        (
            PathBuf,
            Option<super::official::VerifiedCopy>,
            std::fs::File,
        ),
        String,
    > {
        if !listing.official {
            let opened =
                Folder::open_read_only(&listing.folder).map_err(|_| "its folder is gone")?;
            Self::approved_in(listing, &opened, approved)?;
            let pinned = opened.pinned().map_err(|_| "its folder is gone")?;
            return Ok((listing.folder.clone(), None, pinned));
        }
        let copy = self.verified_official(listing, true)?;
        Self::approved_in(listing, &copy.folder, approved)?;
        let root = copy
            .checked_root()
            .map_err(|_| "its folder is gone".to_owned())?;
        let pinned = copy.folder.pinned().map_err(|_| "its folder is gone")?;
        Ok((root, Some(copy), pinned))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_account_home_comes_from_the_system_when_home_is_unset() {
        let home = account_home().expect("the test account has a home folder");
        assert!(home.is_absolute());
        assert!(home.is_dir(), "{}", home.display());
    }

    #[test]
    fn the_bundled_pin_reads_and_trusts_older_cli_builds() {
        let pin = bundled_pin();
        let text: serde_json::Value = serde_json::from_str(PIN_TEXT).unwrap();
        let built_here = text["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["name"] == "cli")
            .is_some_and(|plugin| plugin["artifacts"].get(PLATFORM_ARTIFACT).is_some());
        let Some(cli) = pin.iter().find(|e| e.name == "cli") else {
            assert!(
                !built_here,
                "the CLI has a {PLATFORM_ARTIFACT} build but isn't pinned"
            );
            return;
        };
        assert!(
            built_here,
            "the CLI is pinned without a {PLATFORM_ARTIFACT} build"
        );
        assert!(cli.trusts(&cli.sha256));
        assert!(cli.trusts(TRUSTED_HISTORY[2]));
        assert!(!cli.trusts(&"0".repeat(64)));
    }

    #[test]
    fn listings_refuse_what_this_ardia_cant_run_or_approve() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let folders = PluginFolders {
            data_dir: data.clone(),
            config_dir: config_dir_for(&data, true, None),
            pin: Vec::new(),
        };
        let write = |name: &str, extra: &str| {
            let folder = folders.user_root().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("plugin.json"),
                format!(r#"{{"manifest":2,"name":"{name}","title":"T"{extra}}}"#),
            )
            .unwrap();
        };
        write("future", r#","requires":"999.0.0""#);
        write("today", &format!(r#","requires":"{APP_VERSION}""#));
        write(
            "launcher",
            r#","contributes":{"settings":{"defaults":{"launchActions":[]}}}"#,
        );
        write(
            "finder",
            r#","contributes":{"settings":{"defaults":{"omniboxProviders":{}}}}"#,
        );
        let found = folders.list();
        let problems = |name: &str| {
            let listing = found.iter().find(|l| l.name == name).unwrap();
            (
                listing.read.manifest.is_some(),
                listing.read.problems.clone(),
            )
        };
        assert_eq!(
            problems("future"),
            (
                false,
                vec![format!(
                    "plugin.json: needs Ardia 999.0.0 or later (this is {APP_VERSION})"
                )]
            )
        );
        assert_eq!(problems("today"), (true, Vec::new()));
        assert_eq!(
            problems("launcher"),
            (false, vec!["plugin.json: contributes.settings.defaults: launchActions needs its own approval in Settings, so a plugin can't set it".to_owned()])
        );
        assert!(!problems("finder").0);
        for (a, b, order) in [
            ("1.2.0-beta.2", "1.2.0-beta.10", std::cmp::Ordering::Less),
            ("1.2.0", "1.2.0-rc.1", std::cmp::Ordering::Greater),
            ("0.10.0", "0.9.9", std::cmp::Ordering::Greater),
        ] {
            assert_eq!(
                ardia_state::ntp_extras::compare_release_versions(a, b),
                Some(order)
            );
        }
    }

    #[test]
    fn lists_user_and_official_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let (folders, copy) = official_kit(dir.path());
        let sha = copy.file_name().unwrap().to_str().unwrap().to_owned();
        let user = folders.user_root().join("notes");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(
            user.join("plugin.json"),
            r#"{"manifest":2,"name":"notes","title":"Notes"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(folders.user_root().join("Bad Name")).unwrap();
        let found = folders.list();
        assert_eq!(
            found.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
            vec!["kit", "notes"]
        );
        assert!(found[0].official);
        assert_eq!(found[0].folder_id, format!("official-{sha}"));
        let official_hash = found[0].hash.clone().unwrap();
        assert!(folders.approved_folder(&found[0], &official_hash).is_ok());
        assert!(found[1].read.manifest.is_some());
        let hash = found[1].hash.clone().unwrap();
        assert!(folders.approved_folder(&found[1], &hash).is_ok());
        std::fs::write(
            user.join("plugin.json"),
            r#"{"manifest":2,"name":"notes","title":"Changed"}"#,
        )
        .unwrap();
        assert!(folders.approved_folder(&found[1], &hash).is_err());
        rewrite_sealed(&copy, "bin/tool", b"#!/bin/sh\necho changed\n");
        assert!(
            folders.approved_folder(&found[0], &official_hash).is_err(),
            "an official copy that no longer matches its archive isn't approved"
        );
        assert!(folders.data_folder("notes").unwrap().join("tmp").is_dir());
        assert!(folders.data_folder("../x").is_none());
    }

    fn official_kit(dir: &Path) -> (PluginFolders, PathBuf) {
        use crate::plugins::official::tests::{fetch_from, good_archive, pin_entry};
        let data = dir.join("data");
        let archive = good_archive("kit");
        let entry = pin_entry("kit", &archive);
        let fetched = fetch_from(&data, &entry, &archive).unwrap();
        let store = crate::plugins::official::Store::new(data.join(OFFICIAL_FOLDER));
        assert!(store.activate("kit", &entry.sha256));
        let folders = PluginFolders {
            data_dir: data.clone(),
            config_dir: config_dir_for(&data, true, None),
            pin: vec![entry],
        };
        (folders, fetched.copy)
    }

    fn rewrite_sealed(copy: &Path, relative: &str, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        let file = copy.join(relative);
        let parent = file.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&file, body).unwrap();
        assert!(crate::plugins::official::seal(copy));
    }

    #[test]
    fn an_official_copy_is_listed_only_while_it_matches_its_pinned_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (folders, copy) = official_kit(dir.path());
        let found = folders.list();
        let kit = found
            .iter()
            .find(|l| l.name == "kit")
            .expect("kit is listed");
        assert!(kit.read.manifest.is_some(), "{:?}", kit.read.problems);
        assert_eq!(kit.identity, folder_identity(&copy));
        rewrite_sealed(&copy, "bin/tool", b"#!/bin/sh\necho changed\n");
        assert!(
            folders.list().iter().all(|l| l.name != "kit"),
            "a sealed copy that no longer matches its archive isn't listed"
        );
    }

    #[test]
    fn an_official_page_stops_serving_once_its_copy_stops_matching_its_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (folders, copy) = official_kit(dir.path());
        let kit = folders
            .list()
            .into_iter()
            .find(|l| l.name == "kit")
            .unwrap();
        let hash = kit.hash.clone().unwrap();
        let source = crate::plugins::page_view::PageSource::bind(
            &kit.folder,
            kit.identity.as_deref().unwrap(),
            &kit.folder_id,
            &hash,
        )
        .unwrap();
        assert_eq!(
            source.read("bin/tool"),
            crate::plugins::page_view::Served::File(b"#!/bin/sh\necho hi\n".to_vec())
        );
        rewrite_sealed(&copy, "bin/tool", b"#!/bin/sh\necho changed\n");
        assert_eq!(
            source.read("bin/tool"),
            crate::plugins::page_view::Served::Mismatched,
            "a file changed inside the approved copy isn't served"
        );
    }

    fn rewrite_keeping_stats(copy: &Path, relative: &str, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        let file = copy.join(relative);
        let before = std::fs::metadata(&file).unwrap();
        assert_eq!(before.len(), body.len() as u64, "the same size");
        let parent = file.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&file, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(before.accessed().unwrap())
                    .set_modified(before.modified().unwrap()),
            )
            .unwrap();
        assert!(crate::plugins::official::seal(copy));
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (after.len(), after.modified().unwrap()),
            (before.len(), before.modified().unwrap())
        );
    }

    fn official_page(folders: &PluginFolders) -> crate::plugins::page_view::PageSource {
        let kit = folders
            .list()
            .into_iter()
            .find(|l| l.name == "kit")
            .unwrap();
        crate::plugins::page_view::PageSource::bind(
            &kit.folder,
            kit.identity.as_deref().unwrap(),
            &kit.folder_id,
            &kit.hash.clone().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn an_official_page_file_rewritten_with_its_size_and_time_kept_is_forbidden() {
        use crate::plugins::page_view::Served;
        let dir = tempfile::tempdir().unwrap();
        let (folders, copy) = official_kit(dir.path());
        let source = official_page(&folders);
        assert_eq!(
            source.read("bin/tool"),
            Served::File(b"#!/bin/sh\necho hi\n".to_vec())
        );
        assert_eq!(source.read("nothing.js"), Served::Missing);
        rewrite_keeping_stats(&copy, "bin/tool", b"#!/bin/sh\necho no\n");
        assert_eq!(
            source.read("bin/tool"),
            Served::Mismatched,
            "bytes that differ from the pinned download are never handed to the page"
        );
        assert_eq!(
            source.read("plugin.json"),
            Served::File(std::fs::read(copy.join("plugin.json")).unwrap()),
            "the files that still match keep being served"
        );
    }

    #[test]
    fn an_official_page_file_the_download_doesnt_have_is_forbidden() {
        use crate::plugins::page_view::Served;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (folders, copy) = official_kit(dir.path());
        let source = official_page(&folders);
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(copy.join("planted.js"), b"1").unwrap();
        assert!(crate::plugins::official::seal(&copy));
        assert_eq!(source.read("planted.js"), Served::Mismatched);
    }

    #[test]
    fn an_official_launch_runs_the_entry_it_hashed_and_refuses_a_rewritten_one() {
        let dir = tempfile::tempdir().unwrap();
        let (folders, copy) = official_kit(dir.path());
        let kit = folders
            .list()
            .into_iter()
            .find(|l| l.name == "kit")
            .unwrap();
        let hash = kit.hash.clone().unwrap();
        let (root, verified, pinned) = folders.launch_folder(&kit, &hash).unwrap();
        assert_eq!(
            Some(format!(
                "{}:{}",
                std::os::unix::fs::MetadataExt::dev(&pinned.metadata().unwrap()),
                std::os::unix::fs::MetadataExt::ino(&pinned.metadata().unwrap())
            )),
            kit.identity,
            "the launch carries the very folder its approval checked"
        );
        let real = std::fs::canonicalize(&copy).unwrap();
        assert_eq!(root, real);
        let verified = verified.expect("an official launch is checked against its download");
        assert_eq!(verified.checked_file("bin/tool"), Ok(real.join("bin/tool")));
        assert_eq!(
            verified.checked_file("bin/other"),
            Err(crate::plugins::official::CopyProblem::Changed)
        );
        rewrite_keeping_stats(&copy, "bin/tool", b"#!/bin/sh\necho no\n");
        assert_eq!(
            verified.checked_file("bin/tool"),
            Err(crate::plugins::official::CopyProblem::Changed),
            "the entry is hashed through the descriptor it launches from"
        );
        assert!(
            folders.launch_folder(&kit, &hash).is_err(),
            "a rewritten entry stops the next launch"
        );
    }

    #[test]
    fn an_approved_user_folder_swapped_for_a_link_to_itself_is_refused_like_its_pages() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::fs::canonicalize(dir.path()).unwrap().join("data");
        let folders = PluginFolders {
            data_dir: data.clone(),
            config_dir: config_dir_for(&data, true, None),
            pin: Vec::new(),
        };
        let user = folders.user_root().join("notes");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(
            user.join("plugin.json"),
            r#"{"manifest":2,"name":"notes","title":"Notes"}"#,
        )
        .unwrap();
        let notes = folders
            .list()
            .into_iter()
            .find(|l| l.name == "notes")
            .unwrap();
        assert_eq!(notes.identity.as_deref(), Some(notes.folder_id.as_str()));
        let hash = notes.hash.clone().unwrap();
        assert!(folders.approved_folder(&notes, &hash).is_ok());
        let moved = data.join("moved");
        std::fs::rename(&user, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &user).unwrap();
        assert!(
            crate::plugins::page_view::PageSource::bind(
                &notes.folder,
                &notes.folder_id,
                &notes.folder_id,
                &hash
            )
            .is_err()
        );
        assert!(
            folders.approved_folder(&notes, &hash).is_err(),
            "the folder an approval opens is the one its pages open"
        );
    }
}
