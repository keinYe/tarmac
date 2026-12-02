//! Fonts bundled with the App, made findable by family name in the system text stack.
//!
//! On macOS GPUI hands fallback fonts to CoreText as a cascade list of family names, while the
//! bundled files are only loaded into GPUI's own memory source. CoreText resolves those names
//! against registered fonts, so the files are registered for this process (never system wide).
//! Linux and Windows resolve fallbacks inside GPUI and need nothing here.

use std::path::PathBuf;

/// Registers each font file for the current process. Failures are ignored: a font that is
/// missing or already registered (for example installed by the user) only loses this fallback.
pub fn register_process_fonts(paths: &[PathBuf]) {
    #[cfg(target_os = "macos")]
    for path in paths {
        macos::register(path);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = paths;
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use std::ffi::c_void;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    /// `kCTFontManagerScopeProcess`: visible to this process only, gone when it exits.
    const SCOPE_PROCESS: u32 = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: *const c_void,
            buffer: *const u8,
            length: isize,
            is_directory: u8,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontManagerRegisterFontsForURL(
            font_url: *const c_void,
            scope: u32,
            error: *mut *const c_void,
        ) -> u8;
    }

    pub(super) fn register(path: &Path) {
        let bytes = path.as_os_str().as_bytes();
        let Ok(length) = isize::try_from(bytes.len()) else {
            return;
        };
        // SAFETY: `bytes` outlives the call; a null allocator selects the default allocator.
        let url = unsafe {
            CFURLCreateFromFileSystemRepresentation(ptr::null(), bytes.as_ptr(), length, 0)
        };
        if url.is_null() {
            return;
        }
        let mut error: *const c_void = ptr::null();
        // SAFETY: `url` is a live CFURL and `error` a valid out pointer. The result is ignored on
        // purpose, see `register_process_fonts`; a returned error is owned by us and released.
        unsafe {
            CTFontManagerRegisterFontsForURL(url, SCOPE_PROCESS, &mut error);
            if !error.is_null() {
                CFRelease(error);
            }
            CFRelease(url);
        }
    }
}
