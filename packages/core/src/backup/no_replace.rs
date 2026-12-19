//! Give a complete file a new name, atomically, without ever replacing a file
//! that already has that name (v0.14.0 M4-B).
//!
//! - Everywhere but Android: `link(2)` (`hard_link`), which the OS refuses with
//!   `EEXIST` when the name exists. The old name stays as a second name.
//! - Android: third-party apps may not create hard links. The platform SELinux
//!   policy grants app data files `rename` but never `link`, so `link(2)`
//!   fails with `EACCES` even in app-internal storage. Android publishes with
//!   `renameat2(…, RENAME_NOREPLACE)` instead, which the kernel refuses with
//!   `EEXIST` atomically. The old name disappears.
//!
//! Neither is a check followed by a rename: where the primitive is missing,
//! publication is refused. On Android `renameat2` is used only from API 30,
//! where bionic wraps it and the app seccomp filter allows it; on older
//! releases a disallowed system call kills the process (`SIGSYS`) rather
//! than failing, so publication is refused there instead.

use std::io;
use std::path::Path;

/// How a name was published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// A second name for the same file; the old name still exists.
    HardLink,
    /// The file moved; the old name is gone.
    Rename,
}

/// The method this platform uses.
pub const METHOD: Method = if cfg!(target_os = "android") {
    Method::Rename
} else {
    Method::HardLink
};

/// Give `from` the name `to`, refusing (`ErrorKind::AlreadyExists`) if `to`
/// exists. An error of kind `Unsupported` means this location or platform
/// cannot publish without risking a replacement.
pub fn publish(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "android")]
    {
        android::rename_noreplace(from, to)
    }
    #[cfg(not(target_os = "android"))]
    {
        std::fs::hard_link(from, to)
    }
}

/// Whether [`publish`] works next to `existing`, an existing regular file the
/// caller created: tried on a throwaway name, before any real work. Leaves
/// nothing behind on success.
pub fn probe(existing: &Path) -> io::Result<()> {
    let mut a = existing.as_os_str().to_owned();
    a.push(".probe");
    let a = std::path::PathBuf::from(a);
    match METHOD {
        Method::HardLink => {
            publish(existing, &a)?;
            std::fs::remove_file(&a)
        }
        Method::Rename => {
            let mut b = a.as_os_str().to_owned();
            b.push("2");
            let b = std::path::PathBuf::from(b);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&a)?;
            let moved = publish(&a, &b);
            let _ = std::fs::remove_file(if moved.is_ok() { &b } else { &a });
            moved
        }
    }
}

/// Whether `e` says the location or platform cannot publish safely (as
/// opposed to an ordinary I/O failure such as a full disk).
pub fn is_unsupported(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    match e.raw_os_error() {
        // EPERM: Linux FAT-family and some FUSE filesystems refuse link(2).
        #[cfg(all(unix, not(target_os = "android")))]
        Some(1) => true,
        // EINVAL: the filesystem does not support RENAME_NOREPLACE.
        // ENOSYS: the kernel has no renameat2.
        #[cfg(target_os = "android")]
        Some(22 | 38) => true,
        #[cfg(windows)]
        Some(1 | 50) => true,
        _ => false,
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// First API level whose bionic wraps `renameat2` (and whose app seccomp
    /// filter therefore allows it).
    const MIN_API: u32 = 30;

    fn api_level() -> u32 {
        let mut buf = [0u8; 92]; // PROP_VALUE_MAX
        let name = c"ro.build.version.sdk";
        // SAFETY: `name` is NUL-terminated; `buf` is PROP_VALUE_MAX bytes, the
        // most `__system_property_get` writes (value plus NUL).
        let n = unsafe { libc::__system_property_get(name.as_ptr(), buf.as_mut_ptr().cast()) };
        if n <= 0 {
            return 0;
        }
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .and_then(|s| s.to_str().ok())
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    pub(super) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let level = api_level();
        if level < MIN_API {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "publishing without replacing needs Android 11 (API {MIN_API}) or later; \
                     this device reports API {level}"
                ),
            ));
        }
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both paths are valid NUL-terminated strings that outlive the
        // call; AT_FDCWD makes them relative to the working directory (they are
        // absolute here); the system call reads only those two pointers.
        let r = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_refuses_an_existing_name_and_probe_cleans_up() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"one").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&b, b"two").unwrap_or_else(|e| panic!("{e}"));
        let e = publish(&a, &b).err().map(|e| e.kind());
        assert_eq!(e, Some(io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(&b).unwrap_or_default(), b"two");
        probe(&a).unwrap_or_else(|e| panic!("{e}"));
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap_or_else(|e| panic!("{e}"))
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        let c = dir.path().join("c");
        publish(&a, &c).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(std::fs::read(&c).unwrap_or_default(), b"one");
        assert_eq!(a.exists(), METHOD == Method::HardLink);
    }
}
