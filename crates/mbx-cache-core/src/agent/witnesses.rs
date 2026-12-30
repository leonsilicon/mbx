//! What earlier compilations of an invocation read of the crates below them.
//!
//! An interface key can only be computed from what a compilation read, and
//! that is only known once it is done. So each one leaves a witness, in a file
//! of its invocation, and a later lookup tries them all, the newest first.
//!
//! Wrappers read and write these files themselves: a witness is only wanted
//! after a miss, and is as large as what the compilation read.
//!
//! A wrong or lost witness can cost a lookup, but never restore a wrong
//! result, because the key names the witness and the store has the key.

use crate::CacheDigest;
use eyre::Result;
use log::debug;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// How many witnesses an invocation keeps. Checkouts whose sources differ can
/// read different things, and each of these costs a lookup after a miss.
pub const MAX_INTERFACE_WITNESSES: usize = 8;

/// Where a store keeps the witnesses.
pub fn interface_witness_dir(store: &Path) -> PathBuf {
    store.join("interface-witnesses").join("v1")
}

/// The file with the witnesses of `invocation` in `store`.
pub fn interface_witness_path(store: &Path, invocation: &CacheDigest) -> Result<PathBuf> {
    // Only lowercase hexadecimal digits, so it is safe as a file name.
    invocation.validate()?;
    Ok(interface_witness_dir(store)
        .join(&invocation.hash[..2])
        .join(&invocation.hash))
}

#[derive(Serialize, Deserialize)]
struct Witnesses<T> {
    /// Found again when read, so that a misplaced file is not used.
    invocation: CacheDigest,
    /// The newest first.
    witnesses: Vec<T>,
}

/// The witnesses of `invocation`, the newest first. A missing or damaged file
/// has none.
pub fn read_interface_witnesses<T: DeserializeOwned>(
    store: &Path,
    invocation: &CacheDigest,
) -> Vec<T> {
    let Ok(path) = interface_witness_path(store, invocation) else {
        return Vec::new();
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                debug!("{} was not read: {error}", path.display());
            }
            return Vec::new();
        }
    };
    match serde_json::from_slice::<Witnesses<T>>(&bytes) {
        Ok(found) if found.invocation == *invocation => found.witnesses,
        Ok(_) => {
            debug!("{} is for another invocation", path.display());
            Vec::new()
        }
        Err(error) => {
            debug!("{} has no witnesses: {error}", path.display());
            Vec::new()
        }
    }
}

/// Add a witness, in place of one that `same` says it replaces, and forget the
/// oldest beyond [`MAX_INTERFACE_WITNESSES`].
///
/// Readers see the old file or the new one whole. Of two wrappers that write
/// at once the later one wins, which loses a shortcut and nothing else. Not
/// synced: a file torn by a crash reads as none.
pub fn record_interface_witness<T: Serialize + DeserializeOwned>(
    store: &Path,
    invocation: &CacheDigest,
    witness: T,
    same: impl Fn(&T, &T) -> bool,
) -> Result<()> {
    let path = interface_witness_path(store, invocation)?;
    let mut witnesses = read_interface_witnesses::<T>(store, invocation);
    witnesses.retain(|earlier| !same(earlier, &witness));
    witnesses.insert(0, witness);
    witnesses.truncate(MAX_INTERFACE_WITNESSES);
    let shard = path.parent().expect("a witness file has a parent");
    fs::create_dir_all(shard)?;
    let mut temporary = crate::shared_tempfile_builder().tempfile_in(shard)?;
    temporary.write_all(&serde_json::to_vec(&Witnesses {
        invocation: invocation.clone(),
        witnesses,
    })?)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(left: &(u32, String), right: &(u32, String)) -> bool {
        left.0 == right.0
    }

    #[test]
    fn the_newest_distinct_witnesses_are_kept() {
        let store = tempfile::tempdir().unwrap();
        let unit = CacheDigest::blake3(b"unit");
        assert!(read_interface_witnesses::<(u32, String)>(store.path(), &unit).is_empty());
        for number in 0..10 {
            record_interface_witness(store.path(), &unit, (number, "old".to_string()), same)
                .unwrap();
        }
        // Replaces the one it is the same as, and moves to the front.
        record_interface_witness(store.path(), &unit, (5, "new".to_string()), same).unwrap();
        let found = read_interface_witnesses::<(u32, String)>(store.path(), &unit);
        assert_eq!(found[0], (5, "new".to_string()));
        assert_eq!(
            found.iter().map(|(number, _)| *number).collect::<Vec<_>>(),
            [5, 9, 8, 7, 6, 4, 3, 2]
        );

        let path = store
            .path()
            .join("interface-witnesses/v1")
            .join(&unit.hash[..2])
            .join(&unit.hash);
        assert_eq!(interface_witness_path(store.path(), &unit).unwrap(), path);
        // Every temporary file became the file, and nothing else is left.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_damaged_or_misplaced_file_has_no_witnesses() {
        let store = tempfile::tempdir().unwrap();
        let (unit, other) = (CacheDigest::blake3(b"unit"), CacheDigest::blake3(b"other"));
        let witness = (1, "read".to_string());
        record_interface_witness(store.path(), &unit, witness.clone(), same).unwrap();
        let bytes = fs::read(interface_witness_path(store.path(), &unit).unwrap()).unwrap();
        let path = interface_witness_path(store.path(), &other).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for damaged in [&bytes[..], &bytes[..bytes.len() / 2], b""] {
            fs::write(&path, damaged).unwrap();
            assert!(read_interface_witnesses::<(u32, String)>(store.path(), &other).is_empty());
        }
        // The next compilation repairs it.
        record_interface_witness(store.path(), &other, witness.clone(), same).unwrap();
        assert_eq!(
            read_interface_witnesses::<(u32, String)>(store.path(), &other),
            [witness]
        );
    }

    #[test]
    fn an_invalid_invocation_names_no_file() {
        let store = tempfile::tempdir().unwrap();
        let mut invalid = CacheDigest::blake3(b"unit");
        invalid.hash = "../../escape".into();
        assert!(
            record_interface_witness(store.path(), &invalid, (1, String::new()), same).is_err()
        );
        assert!(read_interface_witnesses::<(u32, String)>(store.path(), &invalid).is_empty());
        assert!(!interface_witness_dir(store.path()).exists());
    }
}
