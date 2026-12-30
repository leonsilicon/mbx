//! What a crate offers and what a compilation read of others.
//!
//! With `-Zinterface-hash`, rustc-vrcode writes three lists beside the
//! metadata of a crate, whose numbers are all 64 bits, little-endian:
//!
//! - `libx.items`: a hash of the rest of the file; the number of items; the key
//!   and hash of each item, sorted; then a (type key, trait key, hash) triple
//!   for every pair of a type and a trait that has impls.
//! - `libx.used`: a line for each crate that was loaded, of its
//!   `StableCrateId`, its number of keys and its path; an empty line; and the
//!   keys that were read, crate by crate. A crate whose metadata refers to
//!   others by number passes those keys on to whatever loads it, so the list is
//!   complete across every level of dependencies.
//! - `libx.symbols`: the keys of the symbols that the generated code needs from
//!   other crates.
//!
//! Two things follow. An *exact* key must name the contents of all loaded
//! crates, because the crate hash no longer covers them. And a library can have
//! a second key, its *interface* key, that names only what was read of them.
//!
//! What was read is only known after a compilation, so each one leaves an
//! [`InterfaceWitness`]. A later compilation of the same invocation asks what
//! the crates below it now say about that witness. The witness is part of the
//! key: a result is only ever found through what its own compilation read.

use super::{
    ActionBuilder, ActionContext, BypassReason, DiscoveredInputs, NIX_STORE_ROOT, PathMapping,
    RustcAction, RustcInputPrediction, RustcInvocation, RustcOutputs, denormalize_path,
    normalize_components,
};
use mbx_cache_core::{CacheDigest, PathAliases};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Raised when an interface key or a witness comes to mean something else.
const INTERFACE_VERSION: u8 = 1;
/// How rustc's metadata starts: its magic, and the version of its format.
const METADATA_HEADER: &[u8] = b"rust\0\0\0\x0b";
/// Where the crate hash (SVH) follows in it.
const CRATE_HASH: std::ops::Range<usize> = 24..40;
/// More crates than any compilation loads. A damaged list must not become an
/// endless one.
const MAX_CRATES: usize = 64 * 1024;

/// Whether a path is what rustc writes for a crate that others can load.
pub(crate) fn is_crate_artifact(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "rmeta" || extension == "rlib")
        || is_dynamic_library(path)
}

fn is_dynamic_library(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| matches!(extension, "dylib" | "so" | "dll"))
}

/// Whether a crate belongs to a toolchain, whose identity every key has.
///
/// Such crates are in `lib/rustlib/<target>/lib`. A standard library that Cargo
/// built (`-Zbuild-std`) is in the target directory like any other crate.
pub fn is_toolchain_crate(path: &Path) -> bool {
    let mut folders = path.iter().rev().skip(1);
    folders.next() == Some(OsStr::new("lib"))
        && folders.next().is_some()
        && folders.next() == Some(OsStr::new("rustlib"))
        && folders.next() == Some(OsStr::new("lib"))
}

/// The numbers in `bytes`, or `None` if they do not divide into any.
fn numbers(bytes: &[u8]) -> Option<Vec<u64>> {
    let (chunks, rest) = bytes.as_chunks::<8>();
    rest.is_empty().then(|| {
        chunks
            .iter()
            .map(|&chunk| u64::from_le_bytes(chunk))
            .collect()
    })
}

/// `libx.items`: what a crate offers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Items {
    header: u64,
    hashes: BTreeMap<u64, u64>,
    /// By type key and trait key.
    impls: BTreeMap<(u64, u64), u64>,
}

impl Items {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let numbers = numbers(bytes)?;
        let (&header, rest) = numbers.split_first()?;
        let (&count, rest) = rest.split_first()?;
        let end = usize::try_from(count).ok()?.checked_mul(2)?;
        let (hashes, impls) = rest.split_at_checked(end)?;
        let (hashes, _) = hashes.as_chunks::<2>();
        let (impls, partial) = impls.as_chunks::<3>();
        if !partial.is_empty() {
            return None;
        }
        Some(Self {
            header,
            hashes: hashes.iter().map(|&[key, hash]| (key, hash)).collect(),
            impls: impls
                .iter()
                .map(|&[ty, of, hash]| ((ty, of), hash))
                .collect(),
        })
    }

    /// Digest what this crate says about the items and symbols that were read.
    ///
    /// Of the impls for a type, only those of traits that the same reader also
    /// knows count: it cannot have noticed another. An item that is gone is
    /// recorded as gone, which no present one equals.
    fn value(&self, keys: &BTreeSet<u64>, links: &BTreeSet<u64>) -> CacheDigest {
        let mut bytes = Vec::with_capacity((keys.len() + links.len()) * 32);
        let own = |bytes: &mut Vec<u8>, key: u64| {
            let hash = self.hashes.get(&key);
            bytes.extend(key.to_le_bytes());
            bytes.push(u8::from(hash.is_some()));
            bytes.extend(hash.copied().unwrap_or_default().to_le_bytes());
        };
        for &key in keys {
            own(&mut bytes, key);
            let impls = self
                .impls
                .range((key, u64::MIN)..=(key, u64::MAX))
                .filter(|((_, of), _)| keys.contains(of))
                .collect::<Vec<_>>();
            bytes.extend((impls.len() as u64).to_le_bytes());
            for ((_, of), hash) in impls {
                bytes.extend(of.to_le_bytes());
                bytes.extend(hash.to_le_bytes());
            }
        }
        // Tells a key that was read from one that is only linked to.
        bytes.extend((keys.len() as u64).to_le_bytes());
        for &key in links {
            own(&mut bytes, key);
        }
        CacheDigest::blake3(&bytes)
    }
}

/// One crate that a compilation loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsedCrate {
    /// Its `StableCrateId`, in hexadecimal digits.
    pub id: String,
    /// The file it was loaded from.
    pub path: PathBuf,
    /// The keys of the items that were read. Empty when only the list of
    /// crates was asked for.
    pub keys: BTreeSet<u64>,
}

/// `libx.used`: the crates that a compilation loaded, and what it read of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsedItems {
    /// Every loaded crate, those of the toolchain included.
    pub crates: Vec<UsedCrate>,
}

impl UsedItems {
    /// Read a whole list. `None` for anything rustc would not have written.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut reader = bytes;
        let mut crates = Vec::new();
        let counts = read_crates(&mut reader, &mut crates)?;
        let mut keys = numbers(reader)?.into_iter();
        for (used, count) in crates.iter_mut().zip(counts) {
            if count > keys.len() {
                return None;
            }
            used.keys = keys.by_ref().take(count).collect();
        }
        keys.next().is_none().then_some(Self { crates })
    }

    /// The length of the text at the start of a list, which has the paths.
    /// Everything after it is numbers, in which no path may be looked for.
    pub fn text_len(bytes: &[u8]) -> usize {
        if bytes.first() == Some(&b'\n') {
            return 1;
        }
        bytes
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .map_or(bytes.len(), |end| end + 2)
    }

    /// The paths of the loaded crates in the list at `path`.
    fn paths(path: &Path) -> Option<Vec<PathBuf>> {
        let mut crates = Vec::new();
        read_crates(
            &mut BufReader::new(std::fs::File::open(path).ok()?),
            &mut crates,
        )?;
        Some(crates.into_iter().map(|used| used.path).collect())
    }
}

/// Read the lines of a `.used` file up to the empty one, and the number of keys
/// that each announces.
fn read_crates(reader: &mut impl BufRead, crates: &mut Vec<UsedCrate>) -> Option<Vec<usize>> {
    let mut counts = Vec::new();
    loop {
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).ok()?;
        let line = std::str::from_utf8(line.strip_suffix(b"\n")?).ok()?;
        if line.is_empty() {
            return Some(counts);
        }
        if crates.len() == MAX_CRATES {
            return None;
        }
        let mut parts = line.splitn(3, ' ');
        let id = parts.next()?;
        let count = parts.next()?.parse::<usize>().ok()?;
        let path = PathBuf::from(parts.next()?);
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) || !path.is_absolute()
        {
            return None;
        }
        counts.push(count);
        crates.push(UsedCrate {
            id: id.to_string(),
            path,
            keys: BTreeSet::new(),
        });
    }
}

/// The crate hash in the header of a metadata file.
fn crate_hash(rmeta: &Path) -> Option<String> {
    let mut header = [0_u8; CRATE_HASH.end];
    std::fs::File::open(rmeta)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    header.starts_with(METADATA_HEADER).then(|| {
        header[CRATE_HASH]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    })
}

/// The first number of an `.items` file, which is a hash of all others.
fn items_header(path: &Path) -> Option<u64> {
    let mut header = [0_u8; 8];
    std::fs::File::open(path)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    Some(u64::from_le_bytes(header))
}

/// The crates below whatever loads `externs`, those of the toolchain left out,
/// whose contents an exact key must name.
///
/// They are followed from the `externs` through the `.used` beside each, every
/// one of them in turn: the list of a crate that was restored by its interface
/// key can be from before a crate below it began to load another.
///
/// Where no crate was compiled with `-Zinterface-hash` there is nothing to add,
/// and keys stay as they always were. Where one was, all must have a list, as
/// nothing else says what is below them. `flagged` is whether the loading
/// compilation has the flag itself.
pub fn upstream_crates(
    externs: impl IntoIterator<Item = PathBuf>,
    flagged: bool,
) -> Result<BTreeSet<PathBuf>, BypassReason> {
    let mut pending = externs
        .into_iter()
        .filter(|path| {
            is_crate_artifact(path) && !is_dynamic_library(path) && !is_toolchain_crate(path)
        })
        .collect::<Vec<_>>();
    if !flagged
        && !pending
            .iter()
            .any(|path| path.with_extension("used").exists())
    {
        return Ok(BTreeSet::new());
    }
    let mut crates = BTreeSet::new();
    let mut followed = BTreeSet::new();
    while let Some(path) = pending.pop() {
        let list = path.with_extension("used");
        if !followed.insert(list.clone()) {
            continue;
        }
        // The list names the metadata, and a linker reads the library.
        for extension in ["rmeta", "rlib"] {
            let artifact = path.with_extension(extension);
            if artifact.is_file() {
                crates.insert(artifact);
            }
        }
        for used in UsedItems::paths(&list).ok_or_else(|| missing(&list))? {
            if is_toolchain_crate(&used) {
                continue;
            }
            if is_dynamic_library(&used) {
                crates.insert(used);
            } else {
                pending.push(used);
            }
        }
    }
    Ok(crates)
}

impl RustcInvocation {
    /// The crates that this invocation loads whose contents its exact key must
    /// name, beyond those on the command line.
    ///
    /// A library compiled with `-Zinterface-hash` says so itself, in its
    /// `.used`. Before it is compiled that is the list of the previous
    /// compilation, which is as good as its dep-info: a stored key names what
    /// was really loaded, so a wrong guess finds nothing. For anything else, and
    /// where rustc wrote no list (as for a `cdylib` that is only checked), see
    /// [`upstream_crates`].
    pub fn upstream_crates(
        &self,
        working_dir: &Path,
        outputs: &RustcOutputs,
    ) -> Result<BTreeSet<PathBuf>, BypassReason> {
        if !self.hashes_interfaces() || self.links_upstream_code() {
            return upstream_crates(self.extern_artifacts(working_dir), self.hashes_interfaces());
        }
        // Without one, everything that the externs load is an answer as well. It
        // names more than was read, never less.
        match outputs.companion("used").and_then(UsedItems::paths) {
            Some(crates) => Ok(crates
                .into_iter()
                .filter(|path| !is_toolchain_crate(path))
                .collect()),
            None => upstream_crates(self.extern_artifacts(working_dir), true),
        }
    }
}

fn missing(path: &Path) -> BypassReason {
    BypassReason::MissingRequiredInput(path.display().to_string())
}

/// What an interface key says instead of naming the crates below by content.
#[derive(Debug, Clone, Serialize)]
pub(super) struct InterfaceDescriptor {
    version: u8,
    used: CacheDigest,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols: Option<CacheDigest>,
    crates: Vec<CrateDescriptor>,
}

#[derive(Debug, Clone, Serialize)]
struct CrateDescriptor {
    id: String,
    path: String,
    /// Both are missing for a crate of the toolchain, which the compiler's
    /// identity covers, and for one whose content is among the inputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    crate_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<CacheDigest>,
}

/// How a key can describe a loaded crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum CrateKind {
    /// Part of the toolchain.
    Toolchain,
    /// By its content: a proc macro, whose behavior no list describes, or a
    /// crate that was compiled without `-Zinterface-hash`.
    Content,
    /// By what it says about the items that were read.
    Interface,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WitnessCrate {
    id: String,
    kind: CrateKind,
    /// With placeholders, and only the file name for a crate of the toolchain.
    /// It contains the extra filename by which others find the crate.
    path: String,
    /// The keys that were read and the symbols that are linked to, as 16
    /// hexadecimal digits each.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    keys: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    links: String,
    /// What the crate said about them, and the header of the `.items` that said
    /// so. While that stays the same, the rest need not be read again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<CacheDigest>,
}

/// What one compilation read, by which a later one can ask whether anything it
/// would read has changed.
///
/// A wrong or damaged witness can cost a lookup, but never restore a wrong
/// result: the key is computed from the crates as they are now, and the result
/// is stored with the key that its own compilation had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterfaceWitness {
    version: u8,
    /// Digest of the `.used` file as it is stored, with placeholders.
    used: CacheDigest,
    /// Digest of the `.symbols` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    symbols: Option<CacheDigest>,
    /// The crate's own inputs, and the crates below that count by content.
    inputs: RustcInputPrediction,
    crates: Vec<WitnessCrate>,
}

impl InterfaceWitness {
    /// This witness, with how long its compilation took.
    pub fn with_timing(mut self, duration_ns: u64, cpu_ns: u64) -> Self {
        self.inputs.compiler_duration_ns = duration_ns;
        self.inputs.compiler_cpu_ns = cpu_ns;
        self
    }

    /// Digest of the stored `.used` that this witness is made of.
    pub fn used(&self) -> &CacheDigest {
        &self.used
    }

    /// Digest of the stored `.symbols` that this witness is made of.
    pub fn symbols(&self) -> Option<&CacheDigest> {
        self.symbols.as_ref()
    }

    /// The inputs to hash for the key, and the timing of the compilation.
    pub fn inputs(&self) -> &RustcInputPrediction {
        &self.inputs
    }

    /// Whether two witnesses are for the same thing, so that the newer one
    /// replaces the older.
    pub fn is_same_reading(&self, other: &Self) -> bool {
        self.used == other.used
            && self.symbols == other.symbols
            && self.inputs.inputs == other.inputs.inputs
            && self.inputs.environment == other.inputs.environment
    }
}

fn to_hex(keys: &BTreeSet<u64>) -> String {
    keys.iter().map(|key| format!("{key:016x}")).collect()
}

fn from_hex(text: &str) -> Option<BTreeSet<u64>> {
    let (keys, rest) = text.as_bytes().as_chunks::<16>();
    if !rest.is_empty() {
        return None;
    }
    keys.iter()
        .map(|key| u64::from_str_radix(std::str::from_utf8(key).ok()?, 16).ok())
        .collect()
}

impl RustcInvocation {
    /// Record what a finished compilation read.
    ///
    /// `discovered` has all inputs of its exact key. `used` and `symbols` are
    /// the lists it wrote, and `used_digest` that of the first as it is stored.
    /// Refused where a list is missing: without `.symbols` the generated code
    /// may need anything.
    pub fn interface_witness(
        &self,
        context: &ActionContext,
        discovered: DiscoveredInputs,
        used: &UsedItems,
        used_digest: CacheDigest,
        symbols: Option<&[u8]>,
        aliases: &Rc<PathAliases>,
    ) -> Result<InterfaceWitness, BypassReason> {
        if !self.has_interface_key() {
            return Err(BypassReason::UnsupportedCrateType(
                "an interface key is only for a library".into(),
            ));
        }
        if self.emits_code() && symbols.is_none() {
            return Err(BypassReason::MissingRequiredInput(
                "the list of needed symbols".into(),
            ));
        }
        let linked = match symbols {
            Some(bytes) => numbers(bytes)
                .ok_or_else(|| {
                    BypassReason::MissingRequiredInput("the list of needed symbols".into())
                })?
                .into_iter()
                .collect::<BTreeSet<_>>(),
            None => BTreeSet::new(),
        };
        let builder = ActionBuilder::new(self, context.clone()).resolving_through(aliases);
        let mut crates = Vec::with_capacity(used.crates.len());
        let mut by_interface = BTreeSet::new();
        let mut by_content = BTreeSet::new();
        for used in &used.crates {
            let mut entry = WitnessCrate {
                id: used.id.clone(),
                kind: CrateKind::Toolchain,
                path: String::new(),
                keys: String::new(),
                links: String::new(),
                header: None,
                value: None,
            };
            if is_toolchain_crate(&used.path) {
                entry.path = used
                    .path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .ok_or_else(|| BypassReason::NonUtf8Path(used.path.clone()))?
                    .to_string();
                crates.push(entry);
                continue;
            }
            entry.path = builder.normalize_file_path(&used.path)?;
            let stem = used.path.file_stem().map(OsStr::to_owned);
            let items = (!is_dynamic_library(&used.path)
                && crate_hash(&used.path.with_extension("rmeta")).is_some())
            .then(|| std::fs::read(used.path.with_extension("items")).ok())
            .flatten()
            .and_then(|bytes| Items::parse(&bytes));
            if let Some(items) = items {
                let links = linked
                    .iter()
                    .copied()
                    .filter(|key| items.hashes.contains_key(key) && !used.keys.contains(key))
                    .collect::<BTreeSet<_>>();
                entry.kind = CrateKind::Interface;
                entry.keys = to_hex(&used.keys);
                entry.links = to_hex(&links);
                entry.header = Some(format!("{:016x}", items.header));
                entry.value = Some(items.value(&used.keys, &links));
                by_interface.extend(stem);
            } else {
                entry.kind = CrateKind::Content;
                by_content.extend(stem);
            }
            crates.push(entry);
        }
        crates.sort_by(|left, right| (&left.path, &left.id).cmp(&(&right.path, &right.id)));
        // What is left are the crate's own files and the crates that count by
        // content. An `--extern` that rustc never loaded cannot have mattered.
        let externs = self.extern_artifacts(&context.working_dir);
        let described = discovered
            .inputs
            .iter()
            .map(|input| input.path.clone())
            .filter(|path| {
                let stem = path.file_stem().unwrap_or_default();
                (externs.contains(path) && !by_content.contains(stem))
                    || (is_crate_artifact(path) && by_interface.contains(stem))
            })
            .collect();
        let discovered = discovered.without(&described);
        Ok(InterfaceWitness {
            version: INTERFACE_VERSION,
            used: used_digest,
            symbols: symbols.map(CacheDigest::blake3),
            inputs: self.prediction_with_aliases(context, &discovered, aliases)?,
            crates,
        })
    }

    /// The interface key of this invocation, if it were to read what `witness`
    /// did.
    ///
    /// `context` has the inputs of [`InterfaceWitness::inputs`] as they are now,
    /// and the crates below are read here. Refused if one of them is gone or no
    /// longer says what it offers.
    pub fn interface_action(
        &self,
        context: ActionContext,
        witness: &InterfaceWitness,
        incremental_state: Option<String>,
        aliases: &Rc<PathAliases>,
    ) -> Result<RustcAction, BypassReason> {
        if witness.version != INTERFACE_VERSION {
            return Err(BypassReason::UnsupportedPrediction);
        }
        if self.emits_code() && witness.symbols.is_none() {
            return Err(BypassReason::MissingRequiredInput(
                "the list of needed symbols".into(),
            ));
        }
        let hashed = context
            .inputs
            .iter()
            .map(|input| normalize_components(&context.working_dir.join(&input.path)))
            .collect::<BTreeSet<_>>();
        let crates = witness
            .crates
            .iter()
            .map(|entry| entry.describe(&context.path_mappings, &hashed))
            .collect::<Result<Vec<_>, _>>()?;
        ActionBuilder::new(self, context)
            .resolving_through(aliases)
            .carrying_incremental_state(incremental_state)
            .reading(InterfaceDescriptor {
                version: INTERFACE_VERSION,
                used: witness.used.clone(),
                symbols: witness.symbols.clone(),
                crates,
            })
            .build()
    }
}

impl WitnessCrate {
    fn describe(
        &self,
        mappings: &[PathMapping],
        hashed: &BTreeSet<PathBuf>,
    ) -> Result<CrateDescriptor, BypassReason> {
        let mut descriptor = CrateDescriptor {
            id: self.id.clone(),
            path: self.path.clone(),
            crate_hash: None,
            value: None,
        };
        if self.kind == CrateKind::Toolchain {
            return Ok(descriptor);
        }
        let path = denormalize_path(&self.path, mappings, NIX_STORE_ROOT)?;
        if self.kind == CrateKind::Content {
            // The inputs must have its content, or nothing would.
            if !hashed.contains(&path) {
                return Err(missing(&path));
            }
            return Ok(descriptor);
        }
        let rmeta = path.with_extension("rmeta");
        descriptor.crate_hash = Some(crate_hash(&rmeta).ok_or_else(|| missing(&rmeta))?);
        let list = path.with_extension("items");
        let header = items_header(&list).ok_or_else(|| missing(&list))?;
        descriptor.value = if self.value.is_some()
            && self.header.as_deref() == Some(format!("{header:016x}").as_str())
        {
            self.value.clone()
        } else {
            let items = std::fs::read(&list)
                .ok()
                .and_then(|bytes| Items::parse(&bytes))
                .ok_or_else(|| missing(&list))?;
            let keys = from_hex(&self.keys).ok_or(BypassReason::UnsupportedPrediction)?;
            let links = from_hex(&self.links).ok_or(BypassReason::UnsupportedPrediction)?;
            Some(items.value(&keys, &links))
        };
        Ok(descriptor)
    }
}

#[cfg(test)]
#[path = "interface_tests.rs"]
mod tests;
