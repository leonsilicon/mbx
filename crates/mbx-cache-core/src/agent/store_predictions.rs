//! Every prediction of one store, for a process that lends them to others.

use super::borrowed::Lenders;
use super::published::PublishedPredictions;
use super::{BORROWED_MANIFESTS, newest_task_identities, task_manifest_dir};
use crate::{ActionPrediction, CacheDigest, MAX_RECENT_ACTIONS, RecentAction, RecentActions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The predictions of a store that builds keep writing to.
pub struct StorePredictions {
    manifests: PathBuf,
    published: PublishedPredictions,
    /// The indexes of the manifests, as of the last change to their directory.
    lenders: Mutex<Option<(SystemTime, Arc<Lenders>)>>,
}

impl StorePredictions {
    /// Read the predictions of the store at `store`.
    pub fn new(store: &Path) -> Self {
        Self {
            manifests: task_manifest_dir(store),
            published: PublishedPredictions::new(store),
            lenders: Mutex::new(None),
        }
    }

    /// The newest prediction for an invocation, whichever task recorded it.
    ///
    /// What was published on its own comes first: each build replaces it, a
    /// build that is still running included. The manifests have the older ones.
    pub fn find(&self, invocation: &CacheDigest) -> Option<ActionPrediction> {
        self.published
            .find(invocation)
            .or_else(|| self.lenders()?.find(invocation))
    }

    /// What builds published since `since`, newest first, running ones included.
    pub fn recent(&self, since: SystemTime) -> RecentActions {
        RecentActions {
            actions: self
                .published
                .published_since(since, MAX_RECENT_ACTIONS)
                .into_iter()
                .map(|prediction| RecentAction {
                    invocation: prediction.invocation,
                    action: prediction.action,
                    adapter: prediction.adapter,
                })
                .collect(),
        }
    }

    fn lenders(&self) -> Option<Arc<Lenders>> {
        // A manifest is replaced by renaming, which changes the directory.
        let modified = std::fs::metadata(&self.manifests)
            .and_then(|metadata| metadata.modified())
            .ok()?;
        let mut loaded = self.lenders.lock().unwrap();
        if let Some((as_of, lenders)) = loaded.as_ref()
            && *as_of == modified
        {
            return Some(Arc::clone(lenders));
        }
        let lenders = Arc::new(Lenders::load(
            &self.manifests,
            newest_task_identities(&self.manifests, BORROWED_MANIFESTS),
        ));
        *loaded = Some((modified, Arc::clone(&lenders)));
        Some(lenders)
    }
}

#[cfg(test)]
mod tests {
    use super::super::manifest::write_task_manifest_in_dir;
    use super::super::{TASK_ACTION_MANIFEST_VERSION, TaskActionManifest};
    use super::*;

    fn prediction(invocation: &str, payload: &str) -> ActionPrediction {
        ActionPrediction {
            invocation: CacheDigest::blake3(invocation.as_bytes()),
            action: CacheDigest::blake3(payload.as_bytes()),
            adapter: "rustc".into(),
            payload: format!("{payload:?}"),
        }
    }

    #[test]
    fn a_prediction_is_found_in_later_manifests_and_in_running_builds() {
        let store = tempfile::tempdir().unwrap();
        let predictions = StorePredictions::new(store.path());
        let unit = CacheDigest::blake3(b"unit");
        assert_eq!(predictions.find(&unit), None);
        for (task, payload) in [("a", "first"), ("b", "second")] {
            write_task_manifest_in_dir(
                &task_manifest_dir(store.path()),
                &TaskActionManifest {
                    version: TASK_ACTION_MANIFEST_VERSION,
                    task: task.repeat(64),
                    predictions: vec![prediction("unit", payload)],
                },
            )
            .unwrap();
            assert_eq!(predictions.find(&unit), Some(prediction("unit", payload)));
        }
        PublishedPredictions::new(store.path())
            .write(&prediction("unit", "running"))
            .unwrap();
        assert_eq!(predictions.find(&unit), Some(prediction("unit", "running")));
    }
}
