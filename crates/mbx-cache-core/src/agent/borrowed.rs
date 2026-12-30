//! Finding a prediction in other tasks' manifests without reading them.
//!
//! A lockfile that has just changed starts from the predictions of an earlier
//! one, and what that one lacks may be in any manifest of the store. A busy
//! repository has over a hundred of them with thousands of predictions each,
//! more than a gigabyte in all, to answer for a handful of compilations.
//!
//! So each manifest has a small index beside it, in `task-manifests/index/v1`,
//! that says where in the file each invocation's prediction is. It is written
//! with the manifest, and names it by the manifest's own checksum. Where that
//! does not match, because a release without indexes wrote the manifest or a
//! build stopped between the two files, the reader makes the index again.
//!
//! An index only says where to look. What it points at is checked before it is
//! used, against a checksum of its own and against the invocation asked for, so
//! an index that is wrong can only cost a prediction.

use super::manifest::{
    RawPrediction, TASK_MANIFEST_BIN_CHECKSUM_BYTES, raw_predictions, task_manifest_bin_path_in_dir,
};
use super::validate_task_identity;
use crate::{ActionPrediction, CacheDigest};
use eyre::{Result, bail};
use log::debug;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Magic header and version of an index file.
const INDEX_MAGIC: &[u8; 5] = b"MBXI\x01";
/// Header layout: magic and version + the checksum of the indexed manifest.
const INDEX_HEADER_BYTES: usize = INDEX_MAGIC.len() + TASK_MANIFEST_BIN_CHECKSUM_BYTES;
/// Bytes of an invocation's hash an entry is sorted and found by. The record
/// it leads to has the whole digest.
const KEY_BYTES: usize = 8;
/// Entry layout: key + u32 offset + u32 length + the start of the record's
/// BLAKE3 hash.
const ENTRY_BYTES: usize = KEY_BYTES + 4 + 4 + CHECK_BYTES;
const CHECK_BYTES: usize = 8;
/// How many manifests are opened at once. More only compete for the disk and
/// with the compilers that are waiting.
const MAX_READERS: usize = 8;

/// Where a store keeps the indexes of its task manifests: beside them, but
/// outside their directory, so nothing that reads every file there as a
/// manifest meets one.
pub fn task_manifest_index_dir(store: &Path) -> PathBuf {
    store.join("task-manifests").join("index").join("v1")
}

/// The index of the manifest of `task` in `store`.
pub fn task_manifest_index_path(store: &Path, task: &str) -> Result<PathBuf> {
    validate_task_identity(task)?;
    Ok(task_manifest_index_dir(store).join(format!("{task}.idx")))
}

/// [`task_manifest_index_path`], from the directory of the manifests.
fn index_path(manifests: &Path, task: &str) -> PathBuf {
    manifests
        .with_file_name("index")
        .join("v1")
        .join(format!("{task}.idx"))
}

/// The entries of one manifest, sorted by key.
struct Index {
    manifest_checksum: [u8; TASK_MANIFEST_BIN_CHECKSUM_BYTES],
    entries: Vec<[u8; ENTRY_BYTES]>,
}

fn check(record: &[u8]) -> [u8; CHECK_BYTES] {
    blake3::hash(record).as_bytes()[..CHECK_BYTES]
        .try_into()
        .unwrap()
}

impl Index {
    /// Index an encoded manifest, whose own checksum must hold.
    fn of(task: &str, manifest: &[u8]) -> Result<Self> {
        let mut entries = Vec::new();
        for raw in raw_predictions(task, manifest)? {
            let raw = raw?;
            let mut entry = [0; ENTRY_BYTES];
            let (key, rest) = entry.split_at_mut(KEY_BYTES);
            key.copy_from_slice(&raw.invocation_hash()[..KEY_BYTES]);
            rest[..4].copy_from_slice(&u32::try_from(raw.offset)?.to_le_bytes());
            rest[4..8].copy_from_slice(&u32::try_from(raw.bytes.len())?.to_le_bytes());
            rest[8..].copy_from_slice(&check(raw.bytes));
            entries.push(entry);
        }
        entries.sort_unstable();
        Ok(Self {
            manifest_checksum: manifest_checksum(manifest)?,
            entries,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            INDEX_HEADER_BYTES
                + self.entries.len() * ENTRY_BYTES
                + TASK_MANIFEST_BIN_CHECKSUM_BYTES,
        );
        bytes.extend_from_slice(INDEX_MAGIC);
        bytes.extend_from_slice(&self.manifest_checksum);
        bytes.extend_from_slice(self.entries.as_flattened());
        let checksum = blake3::hash(&bytes);
        bytes.extend_from_slice(checksum.as_bytes());
        bytes
    }

    /// `None` for anything but an intact index in this format.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let (body, checksum) =
            bytes.split_at_checked(bytes.len().checked_sub(TASK_MANIFEST_BIN_CHECKSUM_BYTES)?)?;
        let (header, entries) = body.split_at_checked(INDEX_HEADER_BYTES)?;
        let manifest_checksum = header.strip_prefix(INDEX_MAGIC)?.try_into().ok()?;
        let (entries, rest) = entries.as_chunks::<ENTRY_BYTES>();
        if !rest.is_empty() || blake3::hash(body).as_bytes() != checksum {
            return None;
        }
        Some(Self {
            manifest_checksum,
            entries: entries.to_vec(),
        })
    }

    fn write(&self, path: &Path) -> Result<()> {
        let directory = path.parent().expect("a manifest index has a parent");
        fs::create_dir_all(directory)?;
        let mut temporary = crate::shared_tempfile_builder().tempfile_in(directory)?;
        temporary.write_all(&self.encode())?;
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    /// Where the predictions are whose invocation may be the one with `hash`.
    fn candidates(&self, hash: &[u8; 32]) -> impl Iterator<Item = (u64, usize, [u8; CHECK_BYTES])> {
        let key = &hash[..KEY_BYTES];
        let first = self
            .entries
            .partition_point(|entry| &entry[..KEY_BYTES] < key);
        self.entries[first..]
            .iter()
            .take_while(move |entry| &entry[..KEY_BYTES] == key)
            .map(|entry| {
                let number = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
                (
                    number(KEY_BYTES).into(),
                    number(KEY_BYTES + 4) as usize,
                    entry[KEY_BYTES + 8..].try_into().unwrap(),
                )
            })
    }
}

/// The checksum an encoded manifest ends with, which stands for its contents.
fn manifest_checksum(manifest: &[u8]) -> Result<[u8; TASK_MANIFEST_BIN_CHECKSUM_BYTES]> {
    match manifest.last_chunk() {
        Some(checksum) => Ok(*checksum),
        None => bail!("truncated binary task action manifest"),
    }
}

/// Write the index of a manifest that has just been written as `encoded`.
///
/// A reader makes a missing one itself, so a failure is not the manifest's.
pub(super) fn write_index(manifests: &Path, task: &str, encoded: &[u8]) {
    if let Err(error) =
        Index::of(task, encoded).and_then(|index| index.write(&index_path(manifests, task)))
    {
        debug!("the predictions of {task} were not indexed: {error:#}");
    }
}

/// An open manifest and the checksum it ends with. A manifest is replaced by a
/// rename, so what is open here does not change.
fn open_manifest(
    manifests: &Path,
    task: &str,
) -> Result<(File, [u8; TASK_MANIFEST_BIN_CHECKSUM_BYTES])> {
    let mut file = File::open(task_manifest_bin_path_in_dir(manifests, task))?;
    let mut checksum = [0; TASK_MANIFEST_BIN_CHECKSUM_BYTES];
    file.seek(SeekFrom::End(-(TASK_MANIFEST_BIN_CHECKSUM_BYTES as i64)))?;
    file.read_exact(&mut checksum)?;
    Ok((file, checksum))
}

/// The index of an open manifest: the one beside it, or a new one where that is
/// missing or describes another manifest.
fn load_index(
    manifests: &Path,
    task: &str,
    file: &mut File,
    checksum: &[u8; TASK_MANIFEST_BIN_CHECKSUM_BYTES],
) -> Result<Index> {
    let path = index_path(manifests, task);
    if let Some(index) = fs::read(&path)
        .ok()
        .and_then(|bytes| Index::decode(&bytes))
        .filter(|index| index.manifest_checksum == *checksum)
    {
        return Ok(index);
    }
    let mut encoded = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut encoded)?;
    let index = Index::of(task, &encoded)?;
    if let Err(error) = index.write(&path) {
        debug!("the index of {task} was not kept: {error:#}");
    }
    Ok(index)
}

/// One manifest to borrow from. Its index is loaded once, and again if the
/// manifest has been replaced since.
struct Lender {
    task: String,
    index: Mutex<Option<Arc<Index>>>,
}

impl Lender {
    fn open(&self, manifests: &Path) -> Result<(File, Arc<Index>)> {
        let (mut file, checksum) = open_manifest(manifests, &self.task)?;
        let mut loaded = self.index.lock().unwrap();
        if let Some(index) = &*loaded
            && index.manifest_checksum == checksum
        {
            return Ok((file, index.clone()));
        }
        let index = Arc::new(load_index(manifests, &self.task, &mut file, &checksum)?);
        *loaded = Some(index.clone());
        Ok((file, index))
    }

    fn find(
        &self,
        manifests: &Path,
        invocation: &CacheDigest,
        hash: &[u8; 32],
    ) -> Result<Option<ActionPrediction>> {
        // Most manifests lack it, which their index says without the file. One
        // replaced since may have gained it, but a store in use always has such
        // manifests, and this build has started without them.
        let known = self.index.lock().unwrap().clone();
        if known.is_none_or(|index| index.candidates(hash).next().is_none()) {
            return Ok(None);
        }
        let (mut file, index) = self.open(manifests)?;
        for (offset, length, expected) in index.candidates(hash) {
            let mut record = vec![0; length];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut record)?;
            if check(&record) != expected {
                bail!("a prediction does not match its index");
            }
            let prediction = RawPrediction::parse(&record)?.decode()?;
            if prediction.invocation == *invocation {
                return Ok(Some(prediction));
            }
        }
        Ok(None)
    }
}

/// The manifests a session borrows predictions from, newest first.
pub(super) struct Lenders {
    manifests: PathBuf,
    lenders: Vec<Lender>,
}

impl Lenders {
    /// Load the index of each of `tasks`, given newest first.
    pub(super) fn load(manifests: &Path, tasks: Vec<String>) -> Self {
        let lenders: Vec<Lender> = tasks
            .into_iter()
            .map(|task| Lender {
                task,
                index: Mutex::new(None),
            })
            .collect();
        let readers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_READERS)
            .min(lenders.len());
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..readers {
                scope.spawn(|| {
                    while let Some(lender) = lenders.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if let Err(error) = lender.open(manifests) {
                            debug!("predictions of {} are not borrowed: {error:#}", lender.task);
                        }
                    }
                });
            }
        });
        Self {
            manifests: manifests.to_owned(),
            lenders,
        }
    }

    /// The prediction the newest manifest that has one holds for `invocation`.
    pub(super) fn find(&self, invocation: &CacheDigest) -> Option<ActionPrediction> {
        let mut hash = [0; 32];
        hex::decode_to_slice(&invocation.hash, &mut hash).ok()?;
        self.lenders.iter().find_map(|lender| {
            lender
                .find(&self.manifests, invocation, &hash)
                .unwrap_or_else(|error| {
                    debug!("no prediction borrowed from {}: {error:#}", lender.task);
                    None
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::manifest::{encode_task_manifest_bin, write_task_manifest_in_dir};
    use super::super::{TASK_ACTION_MANIFEST_VERSION, TaskActionManifest, task_manifest_dir};
    use super::*;

    fn prediction(invocation: &str, payload: &str) -> ActionPrediction {
        ActionPrediction {
            invocation: CacheDigest::blake3(invocation.as_bytes()),
            action: CacheDigest::blake3(format!("{invocation} {payload}").as_bytes()),
            adapter: "rustc".into(),
            payload: payload.into(),
        }
    }

    fn manifest(task: &str, predictions: Vec<ActionPrediction>) -> TaskActionManifest {
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.into(),
            predictions,
        }
    }

    /// Replace a manifest as a release without indexes does.
    fn write_without_index(manifests: &Path, manifest: &TaskActionManifest) {
        let path = task_manifest_bin_path_in_dir(manifests, &manifest.task);
        let next = path.with_extension("next");
        fs::write(&next, encode_task_manifest_bin(manifest).unwrap()).unwrap();
        fs::rename(next, path).unwrap();
    }

    fn payload(lenders: &Lenders, invocation: &str) -> Option<String> {
        lenders
            .find(&CacheDigest::blake3(invocation.as_bytes()))
            .map(|found| found.payload)
    }

    struct Store {
        _directory: tempfile::TempDir,
        root: PathBuf,
        manifests: PathBuf,
        newer: String,
        older: String,
    }

    fn store() -> Store {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let store = Store {
            manifests: task_manifest_dir(&root),
            root,
            newer: "a".repeat(64),
            older: "b".repeat(64),
            _directory: directory,
        };
        for (task, predictions) in [
            (&store.newer, vec![prediction("both", "newer")]),
            (
                &store.older,
                vec![prediction("both", "older"), prediction("one", "older")],
            ),
        ] {
            write_task_manifest_in_dir(&store.manifests, &manifest(task, predictions)).unwrap();
        }
        store
    }

    impl Store {
        fn lenders(&self) -> Lenders {
            Lenders::load(
                &self.manifests,
                vec![self.newer.clone(), self.older.clone()],
            )
        }

        fn index(&self, task: &str) -> PathBuf {
            task_manifest_index_path(&self.root, task).unwrap()
        }
    }

    #[test]
    fn the_newest_manifest_with_a_prediction_lends_it() {
        let store = store();
        assert!(store.index(&store.newer).is_file());
        let lenders = store.lenders();
        assert_eq!(payload(&lenders, "both").as_deref(), Some("newer"));
        assert_eq!(payload(&lenders, "one").as_deref(), Some("older"));
        assert_eq!(payload(&lenders, "neither"), None);
        // Whole, not only its payload.
        assert_eq!(
            lenders.find(&CacheDigest::blake3(b"one")),
            Some(prediction("one", "older"))
        );
    }

    #[test]
    fn an_absent_manifest_lends_nothing_and_stops_nothing() {
        let store = store();
        let lenders = Lenders::load(
            &store.manifests,
            vec!["c".repeat(64), "no identity".into(), store.older.clone()],
        );
        assert_eq!(payload(&lenders, "one").as_deref(), Some("older"));
    }

    #[test]
    fn a_missing_stale_or_broken_index_is_made_again() {
        let store = store();
        let path = store.index(&store.older);
        let intact = fs::read(&path).unwrap();
        let mut broken = intact.clone();
        broken[INDEX_HEADER_BYTES] ^= 1;
        // Written by a release without indexes, which leaves the old one.
        write_without_index(
            &store.manifests,
            &manifest(
                &store.older,
                vec![prediction("added", "older"), prediction("one", "changed")],
            ),
        );
        for left in [None, Some(intact), Some(broken), Some(Vec::new())] {
            match left {
                Some(bytes) => fs::write(&path, bytes).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
            let lenders = store.lenders();
            assert_eq!(payload(&lenders, "added").as_deref(), Some("older"));
            assert_eq!(payload(&lenders, "one").as_deref(), Some("changed"));
            // The next build finds it in order.
            let (_, checksum) = open_manifest(&store.manifests, &store.older).unwrap();
            let kept = Index::decode(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(kept.manifest_checksum, checksum);
        }
    }

    #[test]
    fn a_manifest_replaced_during_the_build_is_read_as_it_is_now() {
        let store = store();
        let lenders = store.lenders();
        write_without_index(
            &store.manifests,
            &manifest(
                &store.older,
                vec![
                    prediction("moves the next one", "older"),
                    prediction("one", "again"),
                ],
            ),
        );
        assert_eq!(payload(&lenders, "one").as_deref(), Some("again"));

        fs::remove_file(task_manifest_bin_path_in_dir(
            &store.manifests,
            &store.older,
        ))
        .unwrap();
        assert_eq!(payload(&lenders, "one"), None);
        assert_eq!(payload(&lenders, "both").as_deref(), Some("newer"));
    }

    #[test]
    fn a_damaged_prediction_is_not_lent() {
        let store = store();
        let path = task_manifest_bin_path_in_dir(&store.manifests, &store.newer);
        let mut bytes = fs::read(&path).unwrap();
        // In the last payload, so the checksum the index names stays the same.
        let at = bytes.len() - TASK_MANIFEST_BIN_CHECKSUM_BYTES - 1;
        bytes[at] ^= 1;
        fs::write(&path, bytes).unwrap();
        // The next manifest still has one.
        assert_eq!(payload(&store.lenders(), "both").as_deref(), Some("older"));

        // Without an index the damage shows as a whole, and nothing is indexed.
        fs::remove_file(store.index(&store.newer)).unwrap();
        assert_eq!(payload(&store.lenders(), "both").as_deref(), Some("older"));
        assert!(!store.index(&store.newer).exists());
    }

    #[test]
    fn invocations_that_share_a_key_are_told_apart() {
        let store = store();
        let mut twin = prediction("one", "twin");
        // Only the end of the hash differs, which no index entry has.
        let last = if twin.invocation.hash.ends_with('0') {
            "1"
        } else {
            "0"
        };
        twin.invocation.hash.replace_range(63.., last);
        write_task_manifest_in_dir(
            &store.manifests,
            &manifest(&store.newer, vec![twin.clone(), prediction("one", "newer")]),
        )
        .unwrap();
        let lenders = store.lenders();
        assert_eq!(payload(&lenders, "one").as_deref(), Some("newer"));
        assert_eq!(lenders.find(&twin.invocation), Some(twin));
    }
}
