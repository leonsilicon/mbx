//! Read what a link needs into memory while rustc compiles the crate.
//!
//! A linker maps its inputs and touches them page by page. On macOS each page
//! that is not in memory is then read by itself, and on an external disk a
//! link of a few hundred crates spent most of its time waiting for them.
//! Reading the same files in large pieces took a quarter of that time. rustc
//! compiles the last crate before it links, so there is time to do it.
//!
//! Best effort: nothing here fails or delays the compilation.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Crate types whose output holds the code of the crates below.
const LINKED: [&str; 5] = ["bin", "cdylib", "dylib", "proc-macro", "staticlib"];
/// A dependency directory with more libraries than this is one that every
/// crate of a target directory shares, old versions included. Cargo's newer
/// layout has a directory for each crate.
const MAX_LIBRARIES: usize = 8;

/// The libraries that a compilation links, or none if it links nothing.
fn libraries(arguments: &[&OsStr], working_dir: &Path) -> BTreeSet<PathBuf> {
    let mut externs = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let (mut emits_link, mut links, mut names_type) = (None, false, false);
    let mut arguments = arguments.iter().filter_map(|argument| argument.to_str());
    while let Some(argument) = arguments.next() {
        if argument == "--test" {
            links = true;
            continue;
        }
        let mut value = |flag: &str| match argument.strip_prefix(flag)? {
            "" => arguments.next(),
            rest if flag.starts_with("--") => rest.strip_prefix('='),
            rest => Some(rest),
        };
        if let Some(kinds) = value("--crate-type") {
            names_type = true;
            links |= kinds.split(',').any(|kind| LINKED.contains(&kind));
        } else if let Some(emits) = value("--emit") {
            emits_link = Some(
                emits_link == Some(true)
                    || emits
                        .split(',')
                        .any(|emit| emit == "link" || emit.starts_with("link=")),
            );
        } else if let Some((_, path)) = value("--extern").and_then(|value| value.split_once('=')) {
            if path.ends_with(".rlib") {
                externs.insert(working_dir.join(path));
            }
        } else if let Some(directory) =
            value("-L").and_then(|value| value.strip_prefix("dependency="))
        {
            directories.insert(working_dir.join(directory));
        }
    }
    // rustc makes a program of a crate that names no type.
    if emits_link == Some(false) || !(links || (!names_type && emits_link.is_some())) {
        return BTreeSet::new();
    }
    for directory in directories {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let found = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension() == Some(OsStr::new("rlib")))
            .take(MAX_LIBRARIES + 1)
            .collect::<Vec<_>>();
        if found.len() <= MAX_LIBRARIES {
            externs.extend(found);
        }
    }
    externs
}

/// Start reading what the compilation with `arguments` links, in the
/// background. This process ending also ends the reads.
#[cfg(target_os = "macos")]
pub(crate) fn read_ahead<'a>(
    arguments: impl Iterator<Item = &'a OsStr>,
    working_dir: Option<&Path>,
) {
    let arguments = arguments.collect::<Vec<_>>();
    let working_dir = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let libraries = libraries(&arguments, &working_dir);
    if !libraries.is_empty() {
        macos::start(libraries.into_iter().collect());
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn read_ahead<'a>(
    _arguments: impl Iterator<Item = &'a OsStr>,
    _working_dir: Option<&Path>,
) {
}

#[cfg(target_os = "macos")]
mod macos {
    use std::fs::File;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::FileExt as _;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    const READERS: usize = 4;
    const CHUNK_BYTES: usize = 4 << 20;

    pub(super) fn start(libraries: Vec<PathBuf>) {
        let Some(budget) = memory().map(|bytes| bytes / 4) else {
            return;
        };
        let libraries = Arc::new(libraries);
        let next = Arc::new(AtomicUsize::new(0));
        let read = Arc::new(AtomicU64::new(0));
        for _ in 0..READERS.min(libraries.len()) {
            let (libraries, next, read) = (libraries.clone(), next.clone(), read.clone());
            // Without a thread the linker reads them itself, as it always did.
            let _ = std::thread::Builder::new().spawn(move || {
                let mut buffer = Vec::new();
                while let Some(path) = libraries.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let Ok(file) = File::open(path) else { continue };
                    let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
                        continue;
                    };
                    if is_in_memory(&file, length) {
                        continue;
                    }
                    // More than this would push out what it read first.
                    if read.fetch_add(length, Ordering::Relaxed) + length > budget {
                        return;
                    }
                    buffer.resize(CHUNK_BYTES, 0);
                    let mut offset = 0;
                    while let Ok(count @ 1..) = file.read_at(&mut buffer, offset) {
                        offset += count as u64;
                    }
                }
            });
        }
    }

    fn memory() -> Option<u64> {
        let mut bytes = 0u64;
        let mut size = std::mem::size_of::<u64>();
        // SAFETY: the name is a C string, and `size` is the size of `bytes`.
        let result = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (result == 0).then_some(bytes)
    }

    /// Whether nearly all of the file is in memory. Mapping it reads nothing.
    pub(super) fn is_in_memory(file: &File, length: u64) -> bool {
        // SAFETY: sysconf has no preconditions.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) });
        let (Ok(size), Ok(page @ 1..)) = (usize::try_from(length), page) else {
            return false;
        };
        if size == 0 {
            return true;
        }
        // SAFETY: a new read-only mapping of an open file, which is unmapped
        // below and never read.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return false;
        }
        let mut pages = vec![0u8; size.div_ceil(page)];
        // SAFETY: `address` maps `size` bytes, and `pages` has a byte for each
        // of their pages.
        let result = unsafe { libc::mincore(address, size, pages.as_mut_ptr().cast()) };
        // SAFETY: unmaps the mapping from above.
        unsafe { libc::munmap(address, size) };
        let resident = pages.iter().filter(|page| **page & 1 == 1).count();
        result == 0 && resident * 10 >= pages.len() * 9
    }
}

#[cfg(test)]
#[path = "link_inputs_tests.rs"]
mod tests;
