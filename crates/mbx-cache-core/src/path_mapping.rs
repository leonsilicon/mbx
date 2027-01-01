use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Mapping from a host-specific absolute root to a stable key placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMapping {
    /// Absolute host path to replace.
    pub root: PathBuf,
    /// Placeholder name without the surrounding `${...}` syntax.
    pub placeholder: String,
}

impl PathMapping {
    /// Map an absolute host path to a stable cache-key placeholder.
    pub fn new(root: impl Into<PathBuf>, placeholder: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            placeholder: placeholder.into(),
        }
    }

    /// Order mappings deepest root first, which is what normalization needs.
    pub fn ordered(mappings: &[PathMapping]) -> Vec<PathMapping> {
        let mut ordered = mappings.to_vec();
        ordered.sort_by_key(|mapping| std::cmp::Reverse(mapping.root.components().count()));
        ordered
    }
}

/// Why a path could not be represented with the configured mappings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathNormalizationError {
    /// An absolute path has no matching stable placeholder.
    UnmappedAbsolutePath(PathBuf),
    /// A path component cannot be represented in the UTF-8 cache key.
    NonUtf8Path(PathBuf),
}

impl fmt::Display for PathNormalizationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnmappedAbsolutePath(path) => {
                write!(
                    formatter,
                    "absolute path has no stable cache mapping: {}",
                    path.display()
                )
            }
            Self::NonUtf8Path(path) => {
                write!(
                    formatter,
                    "cache key paths must be valid UTF-8: {}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for PathNormalizationError {}

/// Map an absolute path to its cache-key placeholder form.
///
/// `mappings` must already be ordered by [`PathMapping::ordered`]. Existing
/// path aliases are resolved while a not-yet-created suffix is preserved.
pub fn normalize_mapped_path(
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
) -> Result<String, PathNormalizationError> {
    let mappings = resolve_path_mappings(mappings);
    normalize_resolved_mapped_path(path, working_dir, &mappings)
}

/// Resolve filesystem aliases in mapping roots once for repeated lookups.
///
/// The returned mappings retain the caller's order and can be passed to
/// [`normalize_resolved_mapped_path`].
pub fn resolve_path_mappings(mappings: &[PathMapping]) -> Vec<PathMapping> {
    mappings
        .iter()
        .map(|mapping| PathMapping {
            root: resolve_mapping_root(&mapping.root),
            placeholder: mapping.placeholder.clone(),
        })
        .collect()
}

/// Normalize a path against mapping roots already resolved by
/// [`resolve_path_mappings`].
pub fn normalize_resolved_mapped_path(
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
) -> Result<String, PathNormalizationError> {
    normalize_resolved_mapped_path_with(&PathAliases::default(), path, working_dir, mappings)
}

/// Directories whose aliases a caller has already resolved.
///
/// One compilation normalizes hundreds of input paths that share a handful of
/// parent directories, and `realpath` walks every component of every one of
/// them. Resolving a parent once and then only the last component of each
/// path costs one `lstat` per path instead of one per component. The memo
/// belongs to the caller and lives as long as the caller wants it to: one
/// action's worth of paths, in practice, which is no longer than a link is
/// assumed to hold between two `realpath` calls today.
#[derive(Debug, Default)]
pub struct PathAliases {
    #[cfg(unix)]
    directories:
        std::cell::RefCell<std::collections::HashMap<PathBuf, std::rc::Rc<ResolvedDirectory>>>,
    files: std::cell::RefCell<std::collections::HashMap<PathBuf, PathBuf>>,
}

/// Maximum names remembered per directory. Large stores must not make a
/// single path lookup proportional to their entire listing. Unlisted names
/// fall back to `canonicalize`, preserving its case and symlink handling.
#[cfg(unix)]
const MAX_DIRECTORY_ENTRIES: usize = 256;

/// A directory as `realpath` would name it, and some names it holds, so a
/// child can be checked against the listing rather than resolved again.
#[cfg(unix)]
#[derive(Debug)]
struct ResolvedDirectory {
    path: PathBuf,
    entries: std::collections::HashSet<std::ffi::OsString>,
}

/// [`normalize_resolved_mapped_path`], resolving directory aliases through
/// `aliases` rather than from scratch.
pub fn normalize_resolved_mapped_path_with(
    aliases: &PathAliases,
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
) -> Result<String, PathNormalizationError> {
    let absolute = if path.is_absolute() {
        normalize_components(path)
    } else {
        normalize_components(&working_dir.join(path))
    };
    let resolved = if absolute.is_absolute() {
        resolve_path_aliases_with(aliases, &absolute)
    } else {
        absolute.clone()
    };
    for mapping in mappings {
        if let Ok(relative) = resolved.strip_prefix(&mapping.root) {
            let suffix = slash_path(relative)?;
            return Ok(if suffix.is_empty() {
                format!("${{{}}}", mapping.placeholder)
            } else {
                format!("${{{}}}/{suffix}", mapping.placeholder)
            });
        }
    }
    Err(PathNormalizationError::UnmappedAbsolutePath(absolute))
}

#[cfg(any(unix, windows))]
fn resolve_path_aliases(path: &Path) -> PathBuf {
    resolve_path_aliases_with(&PathAliases::default(), path)
}

#[cfg(any(unix, windows))]
fn resolve_path_aliases_with(aliases: &PathAliases, path: &Path) -> PathBuf {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match aliases.canonicalize(existing) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return normalize_components(&resolved);
            }
            Err(_) => {
                let Some(name) = existing.file_name() else {
                    return path.to_path_buf();
                };
                missing.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    return path.to_path_buf();
                };
                existing = parent;
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn resolve_path_aliases(path: &Path) -> PathBuf {
    path.to_path_buf()
}

#[cfg(not(any(unix, windows)))]
fn resolve_path_aliases_with(_aliases: &PathAliases, path: &Path) -> PathBuf {
    path.to_path_buf()
}

impl PathAliases {
    /// Reuse up to two intermediate directories beneath a shared root.
    /// Only list the subtree if its physical spelling matches the expected
    /// location. In particular, never follow a redirect into an unrelated store.
    #[cfg(unix)]
    pub fn prime_subtree(&self, path: &Path, root: &Path, expected: &Path) {
        let Ok(suffix) = path.strip_prefix(root) else {
            return;
        };
        if !root.is_absolute() || root.components().any(|c| c == Component::ParentDir) {
            return;
        }
        // Asking for a directory's own path takes one call, where the walk
        // below lists two directories and looks up each component. A build
        // passes hundreds of these, so the walk is only for what the answer
        // does not settle: a link, another spelling, or a missing directory.
        #[cfg(target_os = "macos")]
        if suffix
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            let physical = expected.join(suffix);
            if directory_path(path).as_deref() == Some(physical.as_path()) {
                self.files.borrow_mut().insert(path.to_path_buf(), physical);
                return;
            }
        }
        let mut components = suffix.components();
        let mut directory = root.to_path_buf();
        let mut physical = expected.to_path_buf();
        for depth in 0..=2 {
            let known = self.directories.borrow().get(&directory).cloned();
            if let Some(known) = known {
                if known.path != physical {
                    return;
                }
            } else {
                let resolved = if depth == 0 {
                    canonical_directory(&directory)
                } else {
                    self.canonicalize(&directory)
                };
                if resolved.as_deref().ok() != Some(physical.as_path()) {
                    return;
                }
                self.remember_directory(&directory, physical.clone());
            }
            let Some(Component::Normal(name)) = components.next() else {
                return;
            };
            directory.push(name);
            physical.push(name);
        }
    }

    #[cfg(unix)]
    fn remember_directory(&self, parent: &Path, path: PathBuf) -> std::rc::Rc<ResolvedDirectory> {
        // An unreadable listing leaves every child on the full call.
        let entries = std::fs::read_dir(&path)
            .map(|listing| {
                listing
                    .take(MAX_DIRECTORY_ENTRIES)
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name())
                    .collect()
            })
            .unwrap_or_default();
        let resolved = std::rc::Rc::new(ResolvedDirectory { path, entries });
        self.directories
            .borrow_mut()
            .insert(parent.to_path_buf(), resolved.clone());
        resolved
    }

    /// `std::fs::canonicalize`, through the directories already resolved.
    #[cfg(unix)]
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        if let Some(resolved) = self.files.borrow().get(path) {
            return Ok(resolved.clone());
        }
        let result = self.canonicalize_uncached(path)?;
        self.files
            .borrow_mut()
            .insert(path.to_path_buf(), result.clone());
        Ok(result)
    }

    #[cfg(unix)]
    fn canonicalize_uncached(&self, path: &Path) -> std::io::Result<PathBuf> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return std::fs::canonicalize(path);
        };
        if parent.as_os_str().is_empty() {
            return std::fs::canonicalize(path);
        }
        #[cfg(target_os = "macos")]
        if let Some(resolved) = self.canonicalize_in_parent(path, parent, name) {
            return resolved;
        }
        // Release the lookup before inserting a newly resolved parent.
        let known = self.directories.borrow().get(parent).cloned();
        let resolved_parent = match known {
            Some(resolved) => resolved,
            None => {
                // Resolve ancestors with realpath, which looks up their names
                // without enumerating them. Recursing through this memo would
                // list /nix/store just to reach a header inside one package.
                // A dependency's directory was often resolved as a search path
                // before the artifact inside it is named.
                let resolved = self.files.borrow().get(parent).cloned();
                let physical = match resolved {
                    Some(physical) => physical,
                    None => std::fs::canonicalize(parent)?,
                };
                self.remember_directory(parent, physical)
            }
        };
        let candidate = resolved_parent.path.join(name);
        // The name has to be in the listing as written: on a volume that
        // folds case, `realpath` would answer with the name on disk, and a
        // spelling the listing does not contain takes the full call so that
        // it still does. So does a link, anything beyond the listing budget,
        // and anything the listing predates.
        if resolved_parent.entries.contains(name)
            && !std::fs::symlink_metadata(&candidate)?
                .file_type()
                .is_symlink()
        {
            Ok(candidate)
        } else {
            std::fs::canonicalize(&candidate)
        }
    }

    /// Resolve `path` through its parent without listing that.
    ///
    /// A crate names one file in the directory of each dependency, and the
    /// listing would serve only that one: a build of 1,400 cached crates listed
    /// 88,000 directories. `None` leaves everything that is not a plain file or
    /// directory under the name it was asked for to the walk below.
    #[cfg(target_os = "macos")]
    fn canonicalize_in_parent(
        &self,
        path: &Path,
        parent: &Path,
        name: &std::ffi::OsStr,
    ) -> Option<std::io::Result<PathBuf>> {
        if !parent.is_absolute() {
            return None;
        }
        let known = self.files.borrow().get(parent).cloned().or_else(|| {
            let directories = self.directories.borrow();
            Some(directories.get(parent)?.path.clone())
        });
        let physical = match known {
            Some(physical) => physical,
            None => {
                let physical = match canonical_directory(parent) {
                    Ok(physical) => physical,
                    Err(error) => return Some(Err(error)),
                };
                self.files
                    .borrow_mut()
                    .insert(parent.to_path_buf(), physical.clone());
                physical
            }
        };
        let candidate = physical.join(name);
        if is_stored_as(&candidate, name) {
            return Some(Ok(candidate));
        }
        // A link, another case, or nothing at all.
        Some(std::fs::canonicalize(path))
    }

    /// Windows keeps the plain call: its canonical paths are verbatim, and a
    /// junction is not what `is_symlink` reports.
    #[cfg(windows)]
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        if let Some(resolved) = self.files.borrow().get(path) {
            return Ok(resolved.clone());
        }
        let result = std::fs::canonicalize(path)?;
        self.files
            .borrow_mut()
            .insert(path.to_path_buf(), result.clone());
        Ok(result)
    }
}

/// `std::fs::canonicalize` for what is usually a directory.
///
/// macOS's `realpath` asks for each component on the way, a dozen calls for one
/// of Cargo's directories, and a crate resolves tens of them. The filesystem
/// gives a directory's whole path in one.
pub fn canonical_directory(path: &Path) -> std::io::Result<PathBuf> {
    // It may name the data volume by its mount point, which `realpath` doesn't.
    #[cfg(target_os = "macos")]
    if let Some(physical) = directory_path(path)
        && !physical.starts_with("/System/Volumes")
    {
        return Ok(physical);
    }
    std::fs::canonicalize(path)
}

/// The path the filesystem itself gives a directory, following links to it.
///
/// Only for directories: a file with several hard links has several names, and
/// the filesystem may answer with one that was not asked about.
#[cfg(target_os = "macos")]
fn directory_path(path: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    // `sys/vnode.h`; the libc crate does not have it.
    const VDIR: u32 = 2;
    // The object type comes before the path.
    let (kind, text) = typed_attribute(path, libc::ATTR_CMN_FULLPATH, 8, 4, 0)?;
    (kind == VDIR && text.starts_with(b"/"))
        .then(|| PathBuf::from(std::ffi::OsString::from_vec(text)))
}

/// Whether the filesystem has `path` under exactly `name`, and not as a link.
///
/// A volume that folds case finds a file by another spelling than its own, and
/// a file with several hard links may answer with the name of another one.
#[cfg(target_os = "macos")]
fn is_stored_as(path: &Path, name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;

    const VLNK: u32 = 5;
    // The name comes before the object type.
    typed_attribute(path, libc::ATTR_CMN_NAME, 4, 12, libc::FSOPT_NOFOLLOW)
        .is_some_and(|(kind, text)| kind != VLNK && text == name.as_bytes())
}

/// The object type of `path` and one of its attributes that is a text. The
/// reply has them in the order of their bits, which `reference` and `kind`
/// follow: where the text's reference and the type are.
#[cfg(target_os = "macos")]
fn typed_attribute(
    path: &Path,
    attribute: u32,
    reference: usize,
    kind: usize,
    options: u32,
) -> Option<(u32, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt;

    // The reply: its length, the object type, and an offset (from the
    // reference's own position) and a length, NUL included, for the text.
    const HEADER: usize = 16;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_OBJTYPE | attribute,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = [0_u8; HEADER + libc::PATH_MAX as usize];
    // SAFETY: `path` is NUL-terminated, `request` is a complete attribute
    // list, and the call writes at most `reply.len()` bytes into `reply`.
    let status = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            std::ptr::from_mut(&mut request).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            options,
        )
    };
    if status != 0 {
        return None;
    }
    let word = |at: usize| Some(u32::from_ne_bytes(reply.get(at..at + 4)?.try_into().ok()?));
    let start = reference.checked_add(word(reference)? as usize)?;
    let end = start.checked_add(word(reference + 4)? as usize)?;
    // A reply that did not fit reports the length it needed.
    let (nul, text) = reply.get(start..end)?.split_last()?;
    (*nul == 0).then(|| Some((word(kind)?, text.to_vec())))?
}

fn resolve_mapping_root(root: &Path) -> PathBuf {
    let root = normalize_components(root);
    if root.is_absolute() {
        // Most are directories that exist, and each crate resolves them several
        // times over.
        #[cfg(target_os = "macos")]
        if let Ok(resolved) = canonical_directory(&root) {
            return resolved;
        }
        resolve_path_aliases(&root)
    } else {
        root
    }
}

fn normalize_components(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn slash_path(path: &Path) -> Result<String, PathNormalizationError> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(
                value
                    .to_str()
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| PathNormalizationError::NonUtf8Path(path.to_path_buf())),
            ),
            _ => None,
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|components| components.join("/"))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn maps_verbatim_windows_paths_to_non_verbatim_roots() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("clippy.toml");
        std::fs::write(&input, "disallowed-methods = []").unwrap();
        let verbatim = std::fs::canonicalize(&input).unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));

        let normalized = normalize_mapped_path(
            &verbatim,
            directory.path(),
            &[PathMapping::new(directory.path(), "workspace")],
        )
        .unwrap();

        assert_eq!(normalized, "${workspace}/clippy.toml");
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    #[test]
    fn resolves_aliases_through_remembered_parents() {
        let directory = tempfile::tempdir().unwrap();
        let aliases = PathAliases::default();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let physical = root.join("physical");
        std::fs::create_dir_all(physical.join("src")).unwrap();
        std::fs::write(physical.join("src").join("lib.rs"), "").unwrap();
        std::fs::write(physical.join("real.rs"), "").unwrap();
        std::os::unix::fs::symlink(&physical, root.join("alias")).unwrap();
        std::os::unix::fs::symlink(physical.join("real.rs"), physical.join("link.rs")).unwrap();
        let mappings = [PathMapping::new(&physical, "workspace")];

        // A directory alias, then a sibling that reuses its resolved parent.
        let through_alias = root.join("alias").join("src").join("lib.rs");
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &through_alias, &root, &mappings)
                .unwrap(),
            "${workspace}/src/lib.rs"
        );
        let sibling = root.join("alias").join("src").join("missing.rs");
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &sibling, &root, &mappings).unwrap(),
            "${workspace}/src/missing.rs"
        );
        // A file that is itself a link resolves to what it names.
        assert_eq!(
            normalize_resolved_mapped_path_with(
                &aliases,
                &physical.join("link.rs"),
                &root,
                &mappings
            )
            .unwrap(),
            "${workspace}/real.rs"
        );
        // And a suffix that does not exist yet is kept as written.
        let unborn = root
            .join("alias")
            .join("target")
            .join("deps")
            .join("out.rlib");
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &unborn, &root, &mappings).unwrap(),
            "${workspace}/target/deps/out.rlib"
        );
        // A file created after its directory was listed is resolved all the
        // same, by the full call the listing cannot vouch for.
        std::fs::write(physical.join("src").join("late.rs"), "").unwrap();
        assert_eq!(
            normalize_resolved_mapped_path_with(
                &aliases,
                &root.join("alias").join("src").join("late.rs"),
                &root,
                &mappings
            )
            .unwrap(),
            "${workspace}/src/late.rs"
        );
    }

    #[test]
    fn shared_prefix_resolution_stays_within_the_physical_subtree() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let build = root.join("build");
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&build, &alias).unwrap();
        std::fs::create_dir_all(build.join("one/id/out")).unwrap();
        std::fs::create_dir_all(root.join("outside/id/out")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), build.join("two")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), build.join("one/id/link")).unwrap();
        let aliases = PathAliases::default();
        for suffix in ["one/id/out", "one/id/link", "one/id/missing", "two/id/out"] {
            let path = alias.join(suffix);
            aliases.prime_subtree(&path, &alias, &build);
        }
        let cached = aliases.directories.borrow();
        assert_eq!(cached.len(), 3);
        assert!(cached.values().all(|d| d.path.starts_with(&build)));
        drop(cached);
        for suffix in ["one/id/out", "one/id/link", "one/id/missing", "two/id/out"] {
            let path = alias.join(suffix);
            assert_eq!(
                resolve_path_aliases_with(&aliases, &path),
                resolve_path_aliases(&path)
            );
        }
    }

    /// Every spelling of a dependency directory has to resolve as `realpath`
    /// resolves it, whether or not one call to the filesystem settled it.
    #[test]
    fn primed_directories_resolve_as_realpath_does() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let build = root.join("Build");
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&build, &alias).unwrap();
        std::fs::create_dir_all(build.join("One/id/out")).unwrap();
        std::fs::create_dir_all(build.join("two/id")).unwrap();
        std::fs::create_dir_all(root.join("outside/id/out")).unwrap();
        std::fs::write(build.join("two/id/file"), "").unwrap();
        std::fs::hard_link(build.join("two/id/file"), build.join("two/id/other")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), build.join("three")).unwrap();
        std::os::unix::fs::symlink(build.join("One/id/out"), build.join("two/id/out")).unwrap();
        let aliases = PathAliases::default();
        for base in [&build, &alias] {
            for suffix in [
                "One/id/out",
                "one/ID/out",
                "One/id/../id/out",
                "One/id/missing",
                "two/id/out",
                "two/id/file",
                "two/id/other",
                "three/id/out",
                "missing/id/out",
            ] {
                let path = base.join(suffix);
                aliases.prime_subtree(&path, base, &build);
                let normalized = normalize_components(&path);
                let expected = std::fs::canonicalize(&normalized)
                    .unwrap_or_else(|_| resolve_path_aliases(&normalized));
                assert_eq!(
                    resolve_path_aliases_with(&aliases, &normalized),
                    expected,
                    "{}",
                    path.display()
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_plain_dependency_directory_is_primed_without_listing_its_parents() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let build = root.join("build");
        let out = build.join("one/id/out");
        std::fs::create_dir_all(&out).unwrap();
        let aliases = PathAliases::default();
        aliases.prime_subtree(&out, &build, &build);
        assert_eq!(aliases.files.borrow().get(&out), Some(&out));
        assert!(aliases.directories.borrow().is_empty());
        // An artifact inside it needs no listing either.
        let artifact = out.join("libone.rmeta");
        std::fs::write(&artifact, "").unwrap();
        assert_eq!(resolve_path_aliases_with(&aliases, &artifact), artifact);
        assert!(aliases.directories.borrow().is_empty());
        // The parents were never proven to be anywhere else than here.
        let elsewhere = PathAliases::default();
        elsewhere.prime_subtree(&out, &build, &root.join("other"));
        assert!(elsewhere.files.borrow().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_filesystem_names_only_directories() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let file = root.join("file");
        std::fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
        assert_eq!(directory_path(&root), Some(root.clone()));
        assert_eq!(directory_path(&root.join("link")), Some(root.clone()));
        assert_eq!(directory_path(&file), None);
        assert_eq!(directory_path(&root.join("missing")), None);
        let mut deep = root.clone();
        while deep.as_os_str().len() < 900 {
            deep.push("d".repeat(100));
        }
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(directory_path(&deep), Some(deep));
    }

    #[test]
    fn large_directory_listings_are_bounded_without_losing_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        for index in 0..MAX_DIRECTORY_ENTRIES * 2 {
            std::fs::write(store.join(format!("header-{index}.h")), "").unwrap();
        }
        std::os::unix::fs::symlink(store.join("header-0.h"), store.join("link.h")).unwrap();
        let aliases = PathAliases::default();
        let mappings = [PathMapping::new(&store, "store")];
        for index in 0..MAX_DIRECTORY_ENTRIES * 2 {
            let name = format!("header-{index}.h");
            assert_eq!(
                normalize_resolved_mapped_path_with(&aliases, &store.join(&name), &root, &mappings)
                    .unwrap(),
                format!("${{store}}/{name}")
            );
        }
        // Only the immediate parent is listed, never its ancestors, and on macOS
        // not even that.
        if cfg!(target_os = "macos") {
            assert!(aliases.directories.borrow().is_empty());
        } else {
            assert_eq!(aliases.directories.borrow().len(), 1);
            assert_eq!(
                aliases.directories.borrow()[&store].entries.len(),
                MAX_DIRECTORY_ENTRIES
            );
        }
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &store.join("link.h"), &root, &mappings)
                .unwrap(),
            "${store}/header-0.h"
        );
        assert_eq!(
            normalize_resolved_mapped_path_with(
                &aliases,
                &store.join("missing/subdir/header.h"),
                &root,
                &mappings
            )
            .unwrap(),
            "${store}/missing/subdir/header.h"
        );
    }

    /// The single call answers as `realpath` does, for every kind of name.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_name_in_a_resolved_parent_resolves_as_realpath_does() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = root.join("store");
        std::fs::create_dir_all(store.join("nested")).unwrap();
        for name in ["plain.rs", "two words.rs", "ünï.rs"] {
            std::fs::write(store.join(name), "").unwrap();
        }
        std::fs::hard_link(store.join("plain.rs"), store.join("second.rs")).unwrap();
        std::os::unix::fs::symlink("plain.rs", store.join("link.rs")).unwrap();
        std::os::unix::fs::symlink("nowhere", store.join("dangling.rs")).unwrap();
        std::os::unix::fs::symlink(&store, root.join("alias")).unwrap();

        let aliases = PathAliases::default();
        for parent in [&store, &root.join("alias")] {
            for name in [
                "plain.rs",
                "two words.rs",
                "ünï.rs",
                "second.rs",
                "link.rs",
                "dangling.rs",
                "nested",
                "PLAIN.rs",
                "missing.rs",
            ] {
                let path = parent.join(name);
                assert_eq!(
                    aliases.canonicalize(&path).ok(),
                    std::fs::canonicalize(&path).ok(),
                    "{}",
                    path.display()
                );
            }
        }
        assert!(is_stored_as(&store.join("plain.rs"), "plain.rs".as_ref()));
        assert!(!is_stored_as(&store.join("link.rs"), "link.rs".as_ref()));
    }

    #[test]
    fn a_retargeted_alias_is_seen_by_the_next_caller() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        for name in ["one", "two"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(root.join(name).join("src").join("lib.rs"), "").unwrap();
        }
        let alias = root.join("alias");
        std::os::unix::fs::symlink(root.join("one"), &alias).unwrap();
        let mappings = [
            PathMapping::new(root.join("one"), "one"),
            PathMapping::new(root.join("two"), "two"),
        ];
        let input = alias.join("src").join("lib.rs");

        let first = PathAliases::default();
        assert_eq!(
            normalize_resolved_mapped_path_with(&first, &input, &root, &mappings).unwrap(),
            "${one}/src/lib.rs"
        );
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(root.join("two"), &alias).unwrap();
        // The memo that resolved it is the caller's, and a new caller starts
        // from the filesystem.
        assert_eq!(
            normalize_resolved_mapped_path_with(&PathAliases::default(), &input, &root, &mappings)
                .unwrap(),
            "${two}/src/lib.rs"
        );
    }

    #[test]
    fn repeated_file_normalizations_are_memoized() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let out_dir = root.join("build/serde/abc123/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let artifact = out_dir.join("libserde.rlib");
        std::fs::write(&artifact, "rlib").unwrap();
        let mappings = [PathMapping::new(root.clone(), "target")];

        let aliases = PathAliases::default();
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &artifact, &root, &mappings).unwrap(),
            "${target}/build/serde/abc123/out/libserde.rlib"
        );
        assert_eq!(
            aliases.files.borrow().get(&artifact),
            Some(&artifact),
            "resolved file path should be memoized for repeated normalizations"
        );
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &artifact, &root, &mappings).unwrap(),
            "${target}/build/serde/abc123/out/libserde.rlib"
        );
    }
}
