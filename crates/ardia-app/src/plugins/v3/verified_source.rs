use std::path::PathBuf;
use std::sync::Arc;

use ardia_shell::{DirectorySource, ModuleSource};

use crate::plugins::official::Pinned;

pub struct VerifiedOfficialSource {
    files: DirectorySource,
    pinned: Arc<Pinned>,
}

impl VerifiedOfficialSource {
    pub fn new(dir: PathBuf, pinned: Arc<Pinned>) -> Self {
        VerifiedOfficialSource {
            files: DirectorySource::new(dir),
            pinned,
        }
    }
}

impl ModuleSource for VerifiedOfficialSource {
    fn read(&self, path: &str) -> Option<String> {
        self.pinned.file(path)?;
        let text = self.files.read(path)?;
        if self.pinned.matches(path, text.as_bytes()) {
            return Some(text);
        }
        log::warn!(target: "ardia_app::plugins::v3", "refused {path}: it changed after Ardia verified its official copy");
        ardia_telemetry::counts::count("plugin_v3_official_module_refused");
        None
    }

    fn exists(&self, path: &str) -> bool {
        self.pinned.file(path).is_some() && self.read(path).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::official::tree_pinned;

    #[test]
    fn every_module_read_matches_the_verified_hash_or_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.js"), "import './lazy.js';").unwrap();
        std::fs::write(dir.path().join("lazy.js"), "export const value = 1;").unwrap();
        let pinned = Arc::new(tree_pinned(dir.path()).unwrap());
        let source = VerifiedOfficialSource::new(dir.path().to_path_buf(), pinned);
        assert_eq!(
            source.read("lazy.js").as_deref(),
            Some("export const value = 1;")
        );
        std::fs::write(dir.path().join("lazy.js"), "export const value = 2;").unwrap();
        std::fs::write(dir.path().join("extra.js"), "export const value = 3;").unwrap();
        assert_eq!(source.read("lazy.js"), None);
        assert!(!source.exists("lazy.js"));
        assert_eq!(source.read("extra.js"), None, "an unpinned file is refused");
        assert!(source.read("main.js").is_some());
    }
}
