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
//! Either way the file keeps its identity (device and inode), so an attribute
//! set on it before publication holds under the new name.
//!
//! Neither is a check followed by a rename: where the primitive is missing,
//! publication is refused. On Android `renameat2` is used only from API 30
//! (Android 11). Below that, the app seccomp filter (API 26–29) is not
//! guaranteed to allow the system call, and a disallowed one kills the
//! process with `SIGSYS` instead of failing, so publication is refused there,
//! before anything is created. The system call is made through `syscall(2)`,
//! not bionic's `renameat2` wrapper (API 30+ only): the library therefore
//! links no symbol that an older bionic lacks and still loads on API 24.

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

/// Whether this platform can publish at all, decided without touching the
/// filesystem. Callers check it first, so an unsupported platform is refused
/// before key derivation, a snapshot or any file is created. An error is of
/// kind `Unsupported`. Whether a particular location supports publication is
/// [`probe`]'s question.
pub fn check_supported() -> io::Result<()> {
    #[cfg(target_os = "android")]
    {
        android::check_api_level()
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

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
/// nothing behind on success. On a platform that cannot publish at all it
/// fails before creating anything.
pub fn probe(existing: &Path) -> io::Result<()> {
    check_supported()?;
    let mut a = existing.as_os_str().to_owned();
    a.push(".probe");
    let a = std::path::PathBuf::from(a);
    match METHOD {
        // Windows: `existing` is held open (`create_held`), and whether another
        // name of a held file can be removed depends on the filesystem, so the
        // probe links a throwaway file instead.
        Method::HardLink if !cfg!(windows) => {
            publish(existing, &a)?;
            std::fs::remove_file(&a)
        }
        Method::HardLink | Method::Rename => {
            let mut b = a.as_os_str().to_owned();
            b.push("2");
            let b = std::path::PathBuf::from(b);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&a)?;
            let published = publish(&a, &b);
            // The probe's own empty file, under whichever names it now has. A
            // failed removal leaves an empty `.probe` file; the result that
            // matters is `published`.
            if published.is_ok() {
                let _ = std::fs::remove_file(&b);
            }
            if published.is_err() || METHOD == Method::HardLink {
                let _ = std::fs::remove_file(&a);
            }
            published
        }
    }
}

/// Create `path` exclusively, owner-only on Unix.
///
/// On Windows, while the returned handle is open no process can delete, rename
/// or replace `path`: the handle does not share delete access, which each of
/// those needs. NTFS keeps this per name: a further hard link of the file is
/// not protected until it is opened itself ([`open_held`]). `std` has no stable
/// file identity there to check a name against before it is removed (as Unix
/// checks device and inode), so a job keeps this handle for as long as a name
/// must stay its own, and closes it just before removing that name. Others can
/// still open, read, write and link the file.
pub(crate) fn create_held(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(SHARE_READ_WRITE);
    }
    options.open(path)
}

/// `FILE_SHARE_READ | FILE_SHARE_WRITE`, without `FILE_SHARE_DELETE`.
#[cfg(windows)]
const SHARE_READ_WRITE: u32 = 0x1 | 0x2;

/// Open `path` for reading, to decide whether to remove it or to keep the name.
/// On Windows, held as by [`create_held`], and a symbolic link (or other
/// reparse point) in its place is opened itself, never followed.
pub(crate) fn open_held(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options
            .share_mode(SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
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

/// The only `unsafe` in `taladb-core` (two libc calls), confined here: the
/// crate denies `unsafe_code` everywhere else.
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
mod android {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::OnceLock;

    /// First API level (Android 11) whose bionic wraps `renameat2`, and from
    /// which the app seccomp filter therefore allows it.
    const MIN_API: u32 = 30;

    /// `PROP_VALUE_MAX`: the most bytes `__system_property_get` writes,
    /// value plus NUL.
    const PROP_VALUE_LEN: usize = libc::PROP_VALUE_MAX as usize;

    /// `ro.build.version.sdk`, read once. 0 if it cannot be read, which
    /// refuses publication (fail closed).
    fn api_level() -> u32 {
        static LEVEL: OnceLock<u32> = OnceLock::new();
        *LEVEL.get_or_init(|| {
            let mut buf = [0u8; PROP_VALUE_LEN];
            let name = c"ro.build.version.sdk";
            // SAFETY: `name` is a NUL-terminated C string literal ('static).
            // `buf` is PROP_VALUE_MAX bytes, the most the function writes (the
            // value and its NUL); it is a live, exclusively borrowed local for
            // the whole call. The function keeps neither pointer. It exists in
            // bionic at every API level this library supports.
            let n = unsafe { libc::__system_property_get(name.as_ptr(), buf.as_mut_ptr().cast()) };
            if n <= 0 {
                return 0;
            }
            CStr::from_bytes_until_nul(&buf)
                .ok()
                .and_then(|s| s.to_str().ok())
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)
        })
    }

    pub(super) fn check_api_level() -> io::Result<()> {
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
        Ok(())
    }

    pub(super) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        // Never reach the system call below API 30 (see the module docs).
        check_api_level()?;
        // A path with an interior NUL cannot name a file: InvalidInput.
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: renameat2(int olddirfd, const char *oldpath, int newdirfd,
        // const char *newpath, unsigned int flags), passed through the
        // variadic syscall(2) in that order with integer arguments of the
        // kernel's widths. Both paths are valid NUL-terminated strings owned
        // by `from` and `to`, which live until the end of this function, so
        // they outlive the call; the kernel only reads them. AT_FDCWD makes a
        // relative path relative to the working directory (callers pass
        // absolute ones). The call is reached only on API 30 or later, where
        // the app seccomp filter allows it. It touches no Rust-visible memory.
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
            // syscall(2) returns -1 and sets errno: EEXIST becomes
            // AlreadyExists; EINVAL/ENOSYS are reported by `is_unsupported`.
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

    /// Windows: a held file can be linked, read and written, but a name it is
    /// held by cannot be deleted, renamed or replaced until the handle is
    /// closed. A second link is held by a handle of its own.
    #[cfg(windows)]
    #[test]
    fn a_held_file_keeps_its_names_until_it_is_closed() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (a, b, other) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("other"),
        );
        let held = create_held(&a).unwrap_or_else(|e| panic!("{e}"));
        assert!(create_held(&a).is_err(), "created exclusively");
        std::fs::write(&a, b"writable").unwrap_or_else(|e| panic!("{e}"));
        probe(&a).unwrap_or_else(|e| panic!("probe: {e}"));
        publish(&a, &b).unwrap_or_else(|e| panic!("publish while held: {e}"));
        let held_link = open_held(&b).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&other, b"other").unwrap_or_else(|e| panic!("{e}"));
        for name in [&a, &b] {
            assert!(std::fs::remove_file(name).is_err(), "deleted {name:?}");
            assert!(std::fs::rename(name, dir.path().join("c")).is_err());
            assert!(std::fs::rename(&other, name).is_err(), "replaced {name:?}");
        }
        drop(held);
        std::fs::remove_file(&a).unwrap_or_else(|e| panic!("{e}"));
        assert!(std::fs::remove_file(&b).is_err(), "still held itself");
        drop(held_link);
        assert_eq!(std::fs::read(&b).unwrap_or_default(), b"writable");
        std::fs::remove_file(&b).unwrap_or_else(|e| panic!("{e}"));
    }
}
