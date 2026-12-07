use std::path::Path;

use ardia_ui::plugins::disclosure::AccessToggle;

use super::grants::GrantBook;
use super::manifest::ManifestV3;
use crate::plugins::records::read_records;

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

pub fn legacy_approved(data_dir: &Path, name: &str) -> bool {
    read_records(data_dir)
        .get(name)
        .is_some_and(|record| record.enabled && record.approved.is_some())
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
    book.set(manifest, AccessToggle::Enabled, true)?;
    if let Err(problem) = book.set(manifest, AccessToggle::UiOverrides, false) {
        let _ = book.turn_off(&manifest.id);
        return Err(problem);
    }
    ardia_telemetry::counts::count("plugin_v3_migrated");
    Ok(Migration::Migrated)
}
