use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::fs_modes::{NO_FOLLOW, OpenFlags, UnixMode, set_file_mode, set_mode};
use crate::plugins::official::{Pinned, PinnedFile, PinnedHasher};
use crate::plugins::programs::Places;

pub const RUNS_FOLDER: &str = "AfterUpdateRuns";

pub struct PrivateCopy {
    folder: PathBuf,
    pub program: PathBuf,
}

impl Drop for PrivateCopy {
    fn drop(&mut self) {
        let _ = set_mode(&self.program, 0o700);
        let _ = std::fs::remove_file(&self.program);
        let _ = std::fs::remove_dir(&self.folder);
    }
}

fn private_folder(parent: &Path) -> Option<PathBuf> {
    match DirBuilder::new().unix_mode(0o700).create(parent) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = std::fs::symlink_metadata(parent).ok()?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return None;
    }
    set_mode(parent, 0o700).ok()?;
    let folder = parent.join(format!(
        "{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    DirBuilder::new().unix_mode(0o700).create(&folder).ok()?;
    Some(folder)
}

pub fn private_copy(source: &Path, expected: &PinnedFile, parent: &Path) -> Option<PrivateCopy> {
    let crate::opened_file::Opened::File(mut input, meta) =
        crate::opened_file::open(source, crate::opened_file::Links::Refuse)
    else {
        return None;
    };
    if !meta.is_file() {
        return None;
    }
    let name = source.file_name()?;
    let folder = private_folder(parent)?;
    let program = folder.join(name);
    let copied = OpenOptions::new()
        .write(true)
        .create_new(true)
        .unix_mode(0o700)
        .open_flags(NO_FOLLOW)
        .open(&program)
        .ok()
        .and_then(|output| {
            let mut hashed = PinnedHasher::new(output, expected);
            std::io::copy(&mut input, &mut hashed).ok()?;
            hashed.flush().ok()?;
            let output = hashed.matched_into()?;
            output.sync_all().ok()?;
            set_file_mode(&output, 0o500).ok()?;
            Some(())
        });
    let copy = PrivateCopy { folder, program };
    copied.map(|()| copy)
}

pub fn for_step(
    places: &Places,
    folder: &Path,
    program: &str,
    pinned: &Pinned,
) -> Option<PrivateCopy> {
    let runs_folder = places
        .store
        .parent()
        .map_or_else(std::env::temp_dir, Path::to_path_buf)
        .join(RUNS_FOLDER);
    private_copy(&folder.join(program), pinned.file(program)?, &runs_folder)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use sha2::{Digest, Sha256};

    use super::*;

    fn pin(bytes: &[u8]) -> PinnedFile {
        PinnedFile {
            digest: Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            executable: true,
        }
    }

    #[test]
    fn a_verified_copy_is_private_read_only_and_gone_after_use() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tool");
        std::fs::write(&source, b"#!/bin/sh\nexit 0\n").unwrap();
        let parent = dir.path().join(RUNS_FOLDER);
        let copy = private_copy(&source, &pin(b"#!/bin/sh\nexit 0\n"), &parent).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&copy.program), 0o500);
        assert_eq!(mode(copy.program.parent().unwrap()), 0o700);
        assert_eq!(mode(&parent), 0o700);
        assert_eq!(
            std::fs::read(&copy.program).unwrap(),
            b"#!/bin/sh\nexit 0\n"
        );
        let folder = copy.program.parent().unwrap().to_path_buf();
        drop(copy);
        assert!(!folder.exists());
    }

    fn current_version(places: &Places, name: &str, body: &str) -> PathBuf {
        let store = places.plugin_store("kit");
        let folder = store.join(name);
        std::fs::create_dir_all(folder.join(crate::plugins::programs::LEASES)).unwrap();
        std::fs::create_dir_all(folder.join("bin")).unwrap();
        std::fs::write(folder.join("bin/kit"), format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(
            folder.join("bin/kit"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(crate::plugins::os_fs::pointer::swap(
            &store,
            crate::plugins::programs::CURRENT,
            name
        ));
        folder
    }

    fn run_of(places: &Places, version: &str, pinned: Arc<Pinned>) -> super::super::Run {
        super::super::Run {
            plugin: "kit".into(),
            version: version.into(),
            steps: vec![("bin/kit".into(), Vec::new())],
            places: places.clone(),
            trusted: Box::new(|_| true),
            pinned: Some(pinned),
            environment: vec![("PATH".into(), "/usr/bin:/bin".into())],
            still_asked: Box::new(|| true),
        }
    }

    #[test]
    fn after_update_runs_the_verified_bytes_and_never_a_program_swapped_after_the_check() {
        use super::super::{Outcome, Runs, run_steps};
        let runs = Runs::default();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let mut places = Places::new(root.join("Programs"), root.join("bin"));
        places.confined = Some(root.clone());
        let good = root.join("good");
        let evil = root.join("evil");
        let first = current_version(&places, "1.0.0-a", &format!("touch {}", good.display()));
        let pinned = Arc::new(crate::plugins::official::tree_pinned(&first).unwrap());
        assert_eq!(
            run_steps(&runs, &run_of(&places, "1.0.0-a", pinned)),
            Outcome::Marked
        );
        assert!(good.exists());
        let runs_folder = root.join(RUNS_FOLDER);
        assert_eq!(std::fs::read_dir(&runs_folder).unwrap().count(), 0);
        let second = current_version(&places, "1.1.0-b", &format!("touch {}", good.display()));
        let pinned = Arc::new(crate::plugins::official::tree_pinned(&second).unwrap());
        std::fs::write(
            second.join("bin/kit"),
            format!("#!/bin/sh\ntouch {}\n", evil.display()),
        )
        .unwrap();
        assert_eq!(
            run_steps(&runs, &run_of(&places, "1.1.0-b", pinned)),
            Outcome::Failed
        );
        assert!(!evil.exists(), "the swapped program never ran");
        assert_eq!(std::fs::read_dir(&runs_folder).unwrap().count(), 0);
    }

    #[test]
    fn a_copy_whose_bytes_differ_from_the_pin_is_refused_and_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tool");
        std::fs::write(&source, b"#!/bin/sh\necho swapped\n").unwrap();
        let parent = dir.path().join(RUNS_FOLDER);
        assert!(private_copy(&source, &pin(b"#!/bin/sh\nexit 0\n"), &parent).is_none());
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(private_copy(&link, &pin(b"#!/bin/sh\necho swapped\n"), &parent).is_none());
    }
}
