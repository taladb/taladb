//! Exclusion from device backup for restored databases on Apple platforms
//! (v0.14.0 M4-B-F, RB-M4B-06).
//!
//! The React Native iOS module keeps every database excluded from iCloud and
//! device backup (`NSURLIsExcludedFromBackupKey`, set by `initialize`). A
//! restore creates a database before the app opens it, so the restore itself
//! must exclude it: the core calls [`exclude`] on each staging file right
//! after creating it and before writing anything
//! (`RestoreOptions::prepare_staging_file`). Publication keeps the file (a
//! hard link), so the published database and salt carry the attribute from
//! the start, and [`is_excluded`] checks the published names afterwards.
//!
//! The documented API, `kCFURLIsExcludedFromBackupKey` (the CoreFoundation
//! name of `NSURLIsExcludedFromBackupKey`), is called through a handful of
//! CoreFoundation functions, a framework every Apple app links. No crate is
//! added, and the core stays free of Apple code. Other platforms have no such
//! attribute: [`SUPPORTED`] is false and the restore option is refused there.

use std::io;
use std::path::Path;

/// Whether this platform has a device-backup exclusion attribute.
pub(crate) const SUPPORTED: bool = cfg!(target_vendor = "apple");

/// Exclude the file at `path` from device backup.
pub(crate) fn exclude(path: &Path) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        apple::set_excluded(path)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "exclusion from device backup exists only on Apple platforms",
        ))
    }
}

/// Whether the file at `path` is excluded from device backup, read back from
/// the file system.
pub(crate) fn is_excluded(path: &Path) -> io::Result<bool> {
    #[cfg(target_vendor = "apple")]
    {
        apple::get_excluded(path)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Private CoreFoundation calls; not part of the C interface.
///
/// cbindgen:ignore
#[cfg(target_vendor = "apple")]
mod apple {
    use std::ffi::c_void;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    type Boolean = u8;
    type CFIndex = isize;
    type CFTypeID = usize;
    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFURLRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFErrorRef = *mut c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFURLIsExcludedFromBackupKey: CFStringRef;
        static kCFBooleanTrue: CFBooleanRef;
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: CFAllocatorRef,
            buffer: *const u8,
            buf_len: CFIndex,
            is_directory: Boolean,
        ) -> CFURLRef;
        fn CFURLSetResourcePropertyForKey(
            url: CFURLRef,
            key: CFStringRef,
            value: CFTypeRef,
            error: *mut CFErrorRef,
        ) -> Boolean;
        fn CFURLCopyResourcePropertyForKey(
            url: CFURLRef,
            key: CFStringRef,
            value: *mut CFTypeRef,
            error: *mut CFErrorRef,
        ) -> Boolean;
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFBooleanGetTypeID() -> CFTypeID;
        fn CFBooleanGetValue(boolean: CFBooleanRef) -> Boolean;
        fn CFRelease(cf: CFTypeRef);
    }

    /// An owned CFURL for a file path, released on drop.
    struct Url(CFURLRef);

    impl Url {
        fn new(path: &Path) -> io::Result<Self> {
            let bytes = path.as_os_str().as_bytes();
            let len = CFIndex::try_from(bytes.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path too long"))?;
            // SAFETY: `bytes` is a live slice of `len` bytes for the whole
            // call, which copies them; a null allocator selects the default.
            // The function returns a new reference (Create rule) or null.
            let url = unsafe {
                CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), len, 0)
            };
            if url.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot make a file URL for the path",
                ));
            }
            Ok(Self(url))
        }
    }

    impl Drop for Url {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the non-null reference `new` created and
            // owns; it is released exactly once, here.
            unsafe { CFRelease(self.0) }
        }
    }

    fn failed(what: &str) -> io::Error {
        io::Error::other(format!(
            "could not {what} the file's exclusion from device backup"
        ))
    }

    pub(super) fn set_excluded(path: &Path) -> io::Result<()> {
        let url = Url::new(path)?;
        // SAFETY: `url.0` is a valid CFURL owned by `url` for the whole call.
        // The key and value are CoreFoundation's immortal constants, read by
        // value from their statics. A null error pointer asks for no error
        // object, so nothing is returned that would need releasing.
        let ok = unsafe {
            CFURLSetResourcePropertyForKey(
                url.0,
                kCFURLIsExcludedFromBackupKey,
                kCFBooleanTrue,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(failed("set"));
        }
        // A set that reports success is read back from the file system: the
        // guarantee is the attribute on the file, not the return value.
        if get_excluded(path)? {
            Ok(())
        } else {
            Err(failed("verify"))
        }
    }

    pub(super) fn get_excluded(path: &Path) -> io::Result<bool> {
        // A new URL object: CFURL caches resource values per object, so a
        // fresh one reads the file system.
        let url = Url::new(path)?;
        let mut value: CFTypeRef = std::ptr::null();
        // SAFETY: `url.0` is a valid CFURL for the whole call; `value` is a
        // live local the function writes one reference into (Copy rule:
        // owned by us, or null). The key is an immortal constant. A null
        // error pointer asks for no error object.
        let ok = unsafe {
            CFURLCopyResourcePropertyForKey(
                url.0,
                kCFURLIsExcludedFromBackupKey,
                &raw mut value,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(failed("read"));
        }
        if value.is_null() {
            return Ok(false);
        }
        // SAFETY: `value` is a non-null CoreFoundation object we own (Copy
        // rule). Its type is checked before it is read as a CFBoolean, and it
        // is released exactly once, after its last use.
        let excluded = unsafe {
            let excluded =
                CFGetTypeID(value) == CFBooleanGetTypeID() && CFBooleanGetValue(value) != 0;
            CFRelease(value);
            excluded
        };
        Ok(excluded)
    }
}

#[cfg(all(test, target_vendor = "apple", not(miri)))]
mod tests {
    use super::*;

    #[test]
    fn exclusion_is_set_read_back_and_shared_by_a_hard_link() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let a = dir.path().join("a");
        std::fs::write(&a, b"").unwrap_or_else(|e| panic!("{e}"));
        assert!(!is_excluded(&a).unwrap_or(true));
        exclude(&a).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_excluded(&a).unwrap_or(false));
        // Written after the attribute was set: data does not clear it.
        std::fs::write(&a, b"data").unwrap_or_else(|e| panic!("{e}"));
        assert!(is_excluded(&a).unwrap_or(false));
        // A second name for the same file carries it.
        let b = dir.path().join("b");
        std::fs::hard_link(&a, &b).unwrap_or_else(|e| panic!("{e}"));
        std::fs::remove_file(&a).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_excluded(&b).unwrap_or(false));
        // A missing file is an error, not "not excluded".
        assert!(exclude(&dir.path().join("missing")).is_err());
    }
}
