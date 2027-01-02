//! The newest prediction of every invocation, in a file of its own.
//!
//! A task's manifest is written when its build ends, and a build decides once
//! which other manifests it borrows from. So of what another build compiles
//! meanwhile, under another lockfile, neither says anything until later. Here
//! each prediction is written as soon as its unit has been published, under the
//! invocation alone, and read when no manifest has one.
//!
//! Like a borrowed prediction it only says which files to hash: a wrong or old
//! one can cost a lookup, but never restore a wrong result.

use crate::{ActionPrediction, CacheDigest};
use eyre::{Result, bail};
use log::debug;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Where a store keeps the predictions that builds publish one by one.
pub fn published_prediction_dir(store: &Path) -> PathBuf {
    store.join("predictions").join("v1")
}

/// The file with the prediction of `invocation` in `store`.
pub fn published_prediction_path(store: &Path, invocation: &CacheDigest) -> Result<PathBuf> {
    path_in(&published_prediction_dir(store), invocation)
}

fn path_in(directory: &Path, invocation: &CacheDigest) -> Result<PathBuf> {
    // Only lowercase hexadecimal digits, so it is safe as a file name.
    invocation.validate()?;
    Ok(directory.join(&invocation.hash[..2]).join(&invocation.hash))
}

/// The published predictions of one store.
pub(super) struct PublishedPredictions {
    directory: PathBuf,
}

impl PublishedPredictions {
    pub(super) fn new(store: &Path) -> Self {
        Self {
            directory: published_prediction_dir(store),
        }
    }

    /// Replace the prediction of an invocation. Readers see the old one or the
    /// new one whole.
    ///
    /// Not synced: a file torn by a crash reads as no prediction.
    pub(super) fn write(&self, prediction: &ActionPrediction) -> Result<()> {
        prediction.validate()?;
        let path = path_in(&self.directory, &prediction.invocation)?;
        let shard = path.parent().expect("a prediction has a parent");
        fs::create_dir_all(shard)?;
        let mut temporary = crate::shared_tempfile_builder().tempfile_in(shard)?;
        temporary.write_all(&serde_json::to_vec(prediction)?)?;
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    /// The prediction last published for `invocation`.
    pub(super) fn find(&self, invocation: &CacheDigest) -> Option<ActionPrediction> {
        let path = path_in(&self.directory, invocation).ok()?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    debug!("{} was not read: {error}", path.display());
                }
                return None;
            }
        };
        match Self::decode(&bytes, invocation) {
            Ok(prediction) => Some(prediction),
            Err(error) => {
                debug!("{} has no prediction: {error:#}", path.display());
                None
            }
        }
    }

    /// The predictions published since `since`, newest first, at most `limit`.
    ///
    /// Publishing renames a file into its shard, so a shard that is older than
    /// `since` has nothing newer, and its files are not looked at.
    pub(super) fn published_since(&self, since: SystemTime, limit: usize) -> Vec<ActionPrediction> {
        let newer = |path: &Path| {
            fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .filter(|modified| *modified >= since)
        };
        let entries = |path: &Path| fs::read_dir(path).into_iter().flatten().flatten();
        let mut found = entries(&self.directory)
            .filter(|shard| newer(&shard.path()).is_some())
            .flat_map(|shard| entries(&shard.path()))
            .filter_map(|file| Some((newer(&file.path())?, file.path())))
            .collect::<Vec<_>>();
        found.sort_by(|left, right| right.cmp(left));
        found
            .into_iter()
            .filter_map(|(_, path)| {
                let prediction: ActionPrediction =
                    serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
                // Not a temporary file that is still being written.
                let named = path.file_name()? == prediction.invocation.hash.as_str();
                (named && prediction.validate().is_ok()).then_some(prediction)
            })
            .take(limit)
            .collect()
    }

    fn decode(bytes: &[u8], invocation: &CacheDigest) -> Result<ActionPrediction> {
        let prediction: ActionPrediction = serde_json::from_slice(bytes)?;
        prediction.validate()?;
        if prediction.invocation != *invocation {
            bail!("it is for another invocation");
        }
        Ok(prediction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prediction(invocation: &str, payload: &str) -> ActionPrediction {
        ActionPrediction {
            invocation: CacheDigest::blake3(invocation.as_bytes()),
            action: CacheDigest::blake3(format!("{invocation} {payload}").as_bytes()),
            adapter: "rustc".into(),
            // A payload is JSON, here a string.
            payload: format!("{payload:?}"),
        }
    }

    #[test]
    fn a_prediction_is_found_by_its_invocation_and_replaced_whole() {
        let store = tempfile::tempdir().unwrap();
        let published = PublishedPredictions::new(store.path());
        let first = prediction("unit", "first");
        assert_eq!(published.find(&first.invocation), None);
        published.write(&first).unwrap();
        published.write(&prediction("other", "other")).unwrap();
        assert_eq!(published.find(&first.invocation), Some(first.clone()));

        let hash = &first.invocation.hash;
        let path = store
            .path()
            .join("predictions/v1")
            .join(&hash[..2])
            .join(hash);
        assert!(path.is_file());
        assert_eq!(
            published_prediction_path(store.path(), &first.invocation).unwrap(),
            path
        );

        let second = prediction("unit", "second");
        published.write(&second).unwrap();
        assert_eq!(published.find(&first.invocation), Some(second));
        // The temporary file became the prediction, and nothing else is left.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn what_was_published_lately_comes_newest_first() {
        let store = tempfile::tempdir().unwrap();
        let published = PublishedPredictions::new(store.path());
        let start = SystemTime::now() - std::time::Duration::from_secs(1000);
        assert_eq!(published.published_since(start, 9), []);
        let units = ["first", "second", "third"].map(|name| prediction(name, name));
        for (index, unit) in units.iter().enumerate() {
            published.write(unit).unwrap();
            let path = published_prediction_path(store.path(), &unit.invocation).unwrap();
            fs::File::open(&path)
                .unwrap()
                .set_modified(start + std::time::Duration::from_secs(100 * index as u64))
                .unwrap();
            fs::write(path.with_extension("tmp"), b"{").unwrap();
        }
        let [_, second, third] = units;
        let since = start + std::time::Duration::from_secs(50);
        assert_eq!(published.published_since(since, 9), [third.clone(), second]);
        assert_eq!(published.published_since(since, 1), [third]);
    }

    #[test]
    fn a_damaged_or_misplaced_prediction_is_not_used() {
        let store = tempfile::tempdir().unwrap();
        let published = PublishedPredictions::new(store.path());
        let wanted = prediction("unit", "payload");
        published.write(&wanted).unwrap();
        let path = published_prediction_path(store.path(), &wanted.invocation).unwrap();
        let intact = fs::read(&path).unwrap();
        let misplaced = serde_json::to_vec(&prediction("another unit", "payload")).unwrap();
        for bytes in [&intact[..intact.len() / 2], &intact[..0], &misplaced[..]] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(published.find(&wanted.invocation), None);
        }
        // The next publication repairs it.
        published.write(&wanted).unwrap();
        assert_eq!(published.find(&wanted.invocation), Some(wanted));
    }

    #[test]
    fn an_invalid_invocation_names_no_file() {
        let store = tempfile::tempdir().unwrap();
        let published = PublishedPredictions::new(store.path());
        let mut invalid = prediction("unit", "payload");
        invalid.invocation.hash = "../../escape".into();
        assert!(published.write(&invalid).is_err());
        assert_eq!(published.find(&invalid.invocation), None);
        assert!(!published_prediction_dir(store.path()).exists());
    }
}
