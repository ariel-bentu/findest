//! Asks Spotlight which files contain a word, so a content search can read
//! those first. Spotlight's word index is incomplete (it splits words at "_",
//! keeps only part of big files, and lags behind changes), so it only decides
//! the order files are read in; every file is still read.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Whether Spotlight can look up `word`: plain ASCII letters and digits, at
/// least three of them (it treats most punctuation as a word break).
pub(crate) fn can_look_up(word: &str) -> bool {
    word.len() >= 3 && word.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Files under `scope` whose text Spotlight says contains any of `words`
/// (ignoring case), by real path. `None` if Spotlight couldn't be asked.
#[cfg(target_os = "macos")]
pub(crate) fn files_containing(scope: &[PathBuf], words: &[String]) -> Option<HashSet<PathBuf>> {
    if words.is_empty() || !words.iter().all(|w| can_look_up(w)) {
        return None;
    }
    let query: Vec<String> = words.iter().map(|w| format!(r#"kMDItemTextContent == "*{w}*"c"#)).collect();
    mac::run(&query.join(" || "), scope)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn files_containing(_scope: &[PathBuf], _words: &[String]) -> Option<HashSet<PathBuf>> {
    None
}

/// `path` with `.` and `..` resolved, without touching the disk.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::HashSet;
    use std::ffi::{CStr, OsStr, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    /// Runs a Spotlight query synchronously and returns the matching paths.
    pub(super) fn run(query: &str, scope: &[PathBuf]) -> Option<HashSet<PathBuf>> {
        unsafe {
            let text = cf_string(query.as_bytes());
            let q = MDQueryCreate(std::ptr::null(), text, std::ptr::null(), std::ptr::null());
            CFRelease(text);
            if q.is_null() {
                return None;
            }
            let dirs: Vec<CFRef> = scope.iter().map(|p| cf_string(p.as_os_str().as_bytes())).filter(|s| !s.is_null()).collect();
            if !dirs.is_empty() {
                let array = CFArrayCreate(std::ptr::null(), dirs.as_ptr(), dirs.len() as isize, &kCFTypeArrayCallBacks);
                MDQuerySetSearchScope(q, array, 0);
                CFRelease(array);
            }
            for d in dirs {
                CFRelease(d);
            }
            let found = (MDQueryExecute(q, QUERY_SYNCHRONOUS) != 0).then(|| {
                let mut buf = vec![0u8; 4096];
                (0..MDQueryGetResultCount(q))
                    .filter_map(|i| {
                        let item = MDQueryGetResultAtIndex(q, i);
                        let path = if item.is_null() { item } else { MDItemCopyAttribute(item, kMDItemPath) };
                        if path.is_null() {
                            return None;
                        }
                        let ok = CFStringGetCString(path, buf.as_mut_ptr().cast(), buf.len() as isize, UTF8) != 0;
                        CFRelease(path);
                        ok.then(|| PathBuf::from(OsStr::from_bytes(CStr::from_ptr(buf.as_ptr().cast()).to_bytes())))
                    })
                    .collect()
            });
            CFRelease(q);
            found
        }
    }

    unsafe fn cf_string(bytes: &[u8]) -> CFRef {
        unsafe { CFStringCreateWithBytes(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize, UTF8, 0) }
    }

    type CFRef = *const c_void;
    const UTF8: u32 = 0x0800_0100;
    const QUERY_SYNCHRONOUS: usize = 1;

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        static kMDItemPath: CFRef;
        fn MDQueryCreate(alloc: CFRef, query: CFRef, value_attrs: CFRef, sort_attrs: CFRef) -> CFRef;
        fn MDQuerySetSearchScope(query: CFRef, dirs: CFRef, options: u32);
        fn MDQueryExecute(query: CFRef, options: usize) -> u8;
        fn MDQueryGetResultCount(query: CFRef) -> isize;
        fn MDQueryGetResultAtIndex(query: CFRef, index: isize) -> CFRef;
        fn MDItemCopyAttribute(item: CFRef, name: CFRef) -> CFRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: c_void;
        fn CFStringCreateWithBytes(alloc: CFRef, bytes: *const u8, len: isize, encoding: u32, external: u8) -> CFRef;
        fn CFStringGetCString(s: CFRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFArrayCreate(alloc: CFRef, values: *const CFRef, count: isize, callbacks: *const c_void) -> CFRef;
        fn CFRelease(cf: CFRef);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_spotlight_can_look_up() {
        assert!(can_look_up("TODO"));
        assert!(can_look_up("NSString2"));
        assert!(!can_look_up("ab"), "too short");
        assert!(!can_look_up("__init__"), "Spotlight splits words at _");
        assert!(!can_look_up("two words"));
        assert!(!can_look_up("café"));
    }

    #[test]
    fn normalize_resolves_dots() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d.h")), PathBuf::from("/a/c/d.h"));
    }
}
