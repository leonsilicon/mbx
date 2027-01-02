//! Identity of an Android NDK that links a shared library.
//!
//! `aarch64-linux-android34-clang` is a script beside the `clang` it starts,
//! which runs the `ld.lld` beside itself and takes startup objects, compiler
//! runtime and system libraries from the same toolchain folder. So a link
//! depends on what these places hold and not on where the NDK is, and two
//! machines with the same NDK in different home folders share a result.
//!
//! A build can also name a linker of its own: a script that starts this
//! compiler, for instance with another LLD. What such a script does cannot be
//! read from it, so its author has to say so in a file beside it, `<linker>.mbx.json`
//! (see [`Description`]). Without one the link is refused.

use super::{find_recorded, record};
use eyre::{Context as _, Result, bail};
use mbx_cache_core::{CacheDigest, PinnedFile, canonical_json};
use mbx_cache_rustc::LinkerIdentity;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Variables with which `clang` or LLD links differently, or reads files
/// outside the NDK. No build for Android needs them, so they refuse the link.
const REDIRECTIONS: &[&str] = &[
    "CCC_OVERRIDE_OPTIONS",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "LIBRARY_PATH",
    "LLD_IN_TEST",
    "LLD_REPRODUCE",
    "LLD_VERSION",
    "LLVM_OVERRIDE_PRODUCER",
];

/// What a linker that is no NDK's compiler is made of.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Description {
    /// The NDK's compiler that it starts.
    compiler: PathBuf,
    /// All that it does, such as its own text. It enters the key as it is, so
    /// it names the files below instead of paths of this machine.
    text: String,
    /// The other files that it runs or reads and that decide the result, by
    /// the names that `text` has for them. Their contents enter the key.
    files: BTreeMap<String, PathBuf>,
}

/// What links: the compiler of an NDK, and what a script around it adds.
struct Linker {
    compiler: PathBuf,
    text: String,
    /// By their names in the key.
    files: BTreeMap<String, PathBuf>,
    /// The script and its description, which are watched and not hashed: they
    /// may hold paths of this machine.
    watched: Vec<PathBuf>,
}

impl Linker {
    fn read(linker: &Path, target: &str) -> Result<Self> {
        let (compiler, text, own, watched) = if is_ndk_compiler(linker, target) {
            (linker.to_owned(), String::new(), BTreeMap::new(), vec![])
        } else {
            let mut file = linker.as_os_str().to_owned();
            file.push(".mbx.json");
            let file = PathBuf::from(file);
            let contents = std::fs::read(&file).wrap_err_with(|| {
                format!(
                    "{} is no compiler of an Android NDK, and {} does not describe it",
                    linker.display(),
                    file.display()
                )
            })?;
            let Description {
                compiler,
                text,
                files,
            } = serde_json::from_slice(&contents)
                .wrap_err_with(|| format!("{} is not valid", file.display()))?;
            if !is_ndk_compiler(&compiler, target) {
                bail!("{} is no compiler of an Android NDK", compiler.display());
            }
            if let Some(path) = files.values().find(|path| !path.is_absolute()) {
                bail!("{} is not absolute", path.display());
            }
            (compiler, text, files, vec![linker.to_owned(), file])
        };
        let toolchain = compiler
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| eyre::eyre!("the Android compiler is in no toolchain folder"))?;
        let mut files = files_of(toolchain, &compiler, target)?;
        files.extend(
            own.into_iter()
                .map(|(name, path)| (format!("linker:{name}"), path)),
        );
        Ok(Self {
            compiler,
            text,
            files,
            watched,
        })
    }
}

/// Whether `linker` is the compiler of an NDK for `target`, told from where it
/// is and how it is named.
fn is_ndk_compiler(linker: &Path, target: &str) -> bool {
    let name = linker.file_name().and_then(OsStr::to_str);
    let is_named_so = name
        .and_then(|name| name.strip_prefix(target)?.strip_suffix("-clang"))
        .is_some_and(|api| !api.is_empty() && api.bytes().all(|byte| byte.is_ascii_digit()));
    let folders = linker
        .ancestors()
        .skip(1)
        .take(5)
        .filter_map(|folder| folder.file_name()?.to_str())
        .collect::<Vec<_>>();
    is_named_so && matches!(folders[..], ["bin", _, "prebuilt", "llvm", "toolchains"])
}

/// The identity of `linker` for links for `target`, and the state of its
/// files. A caller compares both once the link has run.
pub(crate) fn identity_for(linker: &Path, target: &str) -> Result<(LinkerIdentity, String)> {
    if let Some(name) = REDIRECTIONS
        .iter()
        .find(|name| std::env::var_os(name).is_some())
    {
        bail!("{name} changes what the Android NDK links");
    }
    let described = Linker::read(linker, target)?;
    let pins = described
        .files
        .values()
        .chain(&described.watched)
        .map(|path| {
            PinnedFile::describe(path)
                .filter(|pin| pin.state.is_some())
                .ok_or_else(|| eyre::eyre!("failed to describe {}", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let state = CacheDigest::blake3(&canonical_json(&pins)?).hash;
    // Each link lists the files anew, so a library that was added or removed
    // is noticed too, and their contents are read once for each state.
    let environment = BTreeMap::from([(
        "MBX_ANDROID_LINKER".to_owned(),
        Some(format!("{target} {state}")),
    )]);
    if let Some(identity) = find_recorded(linker, &environment)? {
        return Ok((identity, state));
    }
    let identity = described.identity()?;
    record(linker, &environment, &identity, pins)?;
    Ok((identity, state))
}

impl Linker {
    fn identity(&self) -> Result<LinkerIdentity> {
        let contents = self
            .files
            .iter()
            .map(|(name, path)| {
                let digest = CacheDigest::blake3_file(path)
                    .wrap_err_with(|| format!("failed to read {}", path.display()))?;
                Ok((name, digest))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        Ok(LinkerIdentity {
            driver: self
                .compiler
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| eyre::eyre!("the linker driver path is not valid UTF-8"))?
                .to_owned(),
            driver_version: "Android NDK".into(),
            linker_version: CacheDigest::blake3(&canonical_json(&(&self.text, contents))?).hash,
            crt_objects: BTreeMap::new(),
            sdk: None,
            deployment_target: None,
        })
    }
}

/// Everything in the toolchain folder that a link for `target` runs or may
/// read, by its path in there.
fn files_of(toolchain: &Path, compiler: &Path, target: &str) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    let mut add = |path: PathBuf| -> Result<()> {
        let name = path
            .strip_prefix(toolchain)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| eyre::eyre!("{} has no portable name", path.display()))?
            .to_owned();
        files.insert(name, path);
        Ok(())
    };
    let bin = toolchain.join("bin");
    for path in [compiler.to_owned(), bin.join("clang"), bin.join("ld.lld")] {
        add(path)?;
    }
    // A configuration file adds options to every run of this clang.
    if let Some(configuration) = entries(&bin)?
        .iter()
        .find(|path| path.extension() == Some(OsStr::new("cfg")))
    {
        bail!("{} changes what it links", configuration.display());
    }
    // What clang and LLD load themselves.
    let libraries = toolchain.join("lib");
    for path in entries(&libraries)? {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path.is_file() && (name.ends_with(".dylib") || name.contains(".so")) {
            add(path)?;
        } else if path.is_dir() && name.ends_with("-linux-gnu") {
            add_all(&path, &mut add)?;
        }
    }
    let mut has_runtime = false;
    for version in entries(&libraries.join("clang"))? {
        let runtime = version.join("lib/linux");
        if runtime.is_dir() {
            has_runtime = true;
            add_all(&runtime, &mut add)?;
        }
        add_files(&version, &mut add)?;
    }
    if !has_runtime {
        bail!("{} has no compiler runtime", libraries.display());
    }
    let system = toolchain.join("sysroot/usr/lib");
    add_all(&system.join(target), &mut add)?;
    add_files(&system, &mut add)?;
    Ok(files)
}

fn entries(directory: &Path) -> Result<Vec<PathBuf>> {
    std::fs::read_dir(directory)
        .and_then(|entries| entries.map(|entry| Ok(entry?.path())).collect())
        .wrap_err_with(|| format!("failed to list {}", directory.display()))
}

fn add_files(directory: &Path, add: &mut impl FnMut(PathBuf) -> Result<()>) -> Result<()> {
    entries(directory)?
        .into_iter()
        .filter(|path| path.is_file())
        .try_for_each(add)
}

/// Adds the files below `directory`, those in its folders included. A link to a
/// folder could lead out of the NDK or in a circle, so it refuses.
fn add_all(directory: &Path, add: &mut impl FnMut(PathBuf) -> Result<()>) -> Result<()> {
    for path in entries(directory)? {
        if std::fs::symlink_metadata(&path)?.is_dir() {
            add_all(&path, add)?;
        } else if path.is_file() {
            add(path)?;
        } else {
            bail!("{} is not a file", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "android_tests.rs"]
mod tests;
