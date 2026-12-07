use std::path::Path;

use super::grants::GrantBook;
use super::manifest::ManifestV3;
use crate::plugins::folders::{BUNDLED_FOLDER_ID, OFFICIAL_FOLDER, PinEntry};
use crate::plugins::official::{Store, folder_id, read_manifest_text};
use crate::plugins::records::{approval_hash, read_records};

pub const NOT_OFFICIAL: &str =
    "it isn't the copy Ardia's catalog pins, so it needs your review in Settings › Plugins";
pub const CHANGED_SINCE: &str =
    "it asks for access you haven't reviewed yet, so it needs your review in Settings › Plugins";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Migration {
    Migrated,
    Already,
    NotApproved,
    TurnedOff,
    NeedsReview(String),
}

pub fn legacy_approved(data_dir: &Path, catalog: &[PinEntry], name: &str) -> bool {
    let Some(approved) = read_records(data_dir)
        .remove(name)
        .filter(|record| record.enabled)
        .and_then(|record| record.approved)
    else {
        return false;
    };
    let Some(entry) = catalog.iter().find(|entry| entry.name == name) else {
        return false;
    };
    let store = Store::new(data_dir.join(OFFICIAL_FOLDER));
    let Some(sha) = store.active_sha(name).filter(|sha| entry.trusts(sha)) else {
        return false;
    };
    let Ok(copy) = store.verified_copy(name, &sha, true) else {
        return false;
    };
    read_manifest_text(&copy.path).is_some_and(|text| {
        approved == approval_hash(&text, &folder_id(&sha))
            || approved == approval_hash(&text, BUNDLED_FOLDER_ID)
    })
}

pub fn legacy_installed(data_dir: &Path, name: &str) -> bool {
    let store = Store::new(data_dir.join(OFFICIAL_FOLDER));
    store
        .active_sha(name)
        .is_some_and(|sha| store.verified_copy(name, &sha, true).is_ok())
}

pub fn legacy_enabled(data_dir: &Path, name: &str) -> bool {
    read_records(data_dir)
        .remove(name)
        .is_some_and(|record| record.enabled)
}

pub fn carry_over(
    book: &mut GrantBook,
    manifest: &ManifestV3,
    verified_official: bool,
    legacy_approved: bool,
) -> Result<Migration, String> {
    if !verified_official {
        return Ok(Migration::NeedsReview(NOT_OFFICIAL.to_owned()));
    }
    let hash = manifest.capability_hash();
    match book.get(&manifest.id) {
        Some(grants) if grants.approved == hash && grants.enabled => {
            return Ok(Migration::Already);
        }
        Some(grants) if grants.approved == hash => return Ok(Migration::TurnedOff),
        Some(grants) if !grants.approved.is_empty() => {
            return Ok(Migration::NeedsReview(CHANGED_SINCE.to_owned()));
        }
        _ => {}
    }
    if !legacy_approved {
        return Ok(Migration::NotApproved);
    }
    book.migrate_official_grant(manifest)?;
    ardia_telemetry::counts::count("plugin_v3_migrated");
    Ok(Migration::Migrated)
}
