use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::path::Path;

#[cfg(unix)]
pub const NO_FOLLOW: i32 = libc::O_NOFOLLOW;
#[cfg(unix)]
pub const NO_WAIT: i32 = libc::O_NONBLOCK;

#[cfg(not(unix))]
pub const NO_FOLLOW: i32 = 1;
#[cfg(not(unix))]
pub const NO_WAIT: i32 = 2;

pub const KEEPS_EXECUTE_BITS: bool = cfg!(unix);

pub fn pinned_executable(raw_mode: u64, keeps_execute_bits: bool) -> bool {
    keeps_execute_bits && raw_mode & 0o111 != 0
}

#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

pub trait UnixMode {
    fn unix_mode(&mut self, mode: u32) -> &mut Self;
}

pub trait OpenFlags {
    fn open_flags(&mut self, flags: i32) -> &mut Self;
}

#[cfg(unix)]
impl UnixMode for OpenOptions {
    fn unix_mode(&mut self, mode: u32) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.mode(mode)
    }
}

#[cfg(unix)]
impl UnixMode for DirBuilder {
    fn unix_mode(&mut self, mode: u32) -> &mut Self {
        use std::os::unix::fs::DirBuilderExt;
        self.mode(mode)
    }
}

#[cfg(unix)]
impl OpenFlags for OpenOptions {
    fn open_flags(&mut self, flags: i32) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.custom_flags(flags)
    }
}

#[cfg(not(unix))]
impl UnixMode for OpenOptions {
    fn unix_mode(&mut self, mode: u32) -> &mut Self {
        let _ = mode;
        self
    }
}

#[cfg(not(unix))]
impl UnixMode for DirBuilder {
    fn unix_mode(&mut self, mode: u32) -> &mut Self {
        let _ = mode;
        self
    }
}

#[cfg(windows)]
impl OpenFlags for OpenOptions {
    fn open_flags(&mut self, flags: i32) -> &mut Self {
        use std::os::windows::fs::OpenOptionsExt;
        if flags & NO_FOLLOW != 0 {
            self.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        } else {
            self
        }
    }
}

#[cfg(unix)]
pub fn mode_of(meta: &Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
pub fn mode_of(meta: &Metadata) -> u32 {
    match (meta.is_dir(), meta.permissions().readonly()) {
        (true, false) => 0o755,
        (true, true) => 0o555,
        (false, false) => 0o644,
        (false, true) => 0o444,
    }
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_readonly(mode & 0o222 == 0);
    std::fs::set_permissions(path, permissions)
}

#[cfg(unix)]
pub fn set_file_mode(file: &File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub fn set_file_mode(file: &File, mode: u32) -> std::io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(mode & 0o222 == 0);
    file.set_permissions(permissions)
}
