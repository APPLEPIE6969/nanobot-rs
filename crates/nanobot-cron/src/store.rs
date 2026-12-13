//! The job store.
//!
//! A small JSON file, written atomically. The store is the *authoritative*
//! copy: a job that exists only in memory is a job that vanishes when the
//! process restarts, and a scheduled job that silently stops is worse than one
//! that never existed — the user believes it is running.
//!
//! The write goes to a sibling temp file and is renamed into place, so a crash
//! mid-write cannot leave a truncated store. A truncated store would read as
//! corrupt, and the recovery would be to lose every job.

use std::path::{Path, PathBuf};

use crate::types::CronStore;

/// Why the store could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The file could not be read or written.
    #[error("the cron store at {path} could not be used: {reason}")]
    Io {
        /// The file involved.
        path: String,
        /// What went wrong.
        reason: String,
    },
    /// The file is not valid JSON.
    #[error("the cron store at {path} is corrupt: {reason}")]
    Corrupt {
        /// The file involved.
        path: String,
        /// What went wrong.
        reason: String,
    },
}

/// Reads and writes the job store.
#[derive(Debug, Clone)]
pub struct CronStoreFile {
    path: PathBuf,
}

impl CronStoreFile {
    /// Opens the store at a path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file the store lives in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the store.
    ///
    /// A missing file is an empty store, not an error: a fresh installation
    /// has no jobs and that is not a failure.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Corrupt`] when the file is not valid JSON. It is
    /// reported rather than reset: resetting would silently delete every
    /// scheduled job, and the user would find out when one did not fire.
    pub fn load(&self) -> Result<CronStore, StoreError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CronStore::default());
            }
            Err(err) => {
                return Err(StoreError::Io {
                    path: self.path.display().to_string(),
                    reason: err.to_string(),
                });
            }
        };
        if text.trim().is_empty() {
            return Ok(CronStore::default());
        }
        serde_json::from_str(&text).map_err(|err| StoreError::Corrupt {
            path: self.path.display().to_string(),
            reason: err.to_string(),
        })
    }

    /// Writes the store.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the file cannot be written.
    pub fn save(&self, store: &CronStore) -> Result<(), StoreError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| StoreError::Io {
                path: parent.display().to_string(),
                reason: err.to_string(),
            })?;
        }
        let mut text = serde_json::to_string_pretty(store).map_err(|err| StoreError::Io {
            path: self.path.display().to_string(),
            reason: err.to_string(),
        })?;
        text.push('\n');
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, text).map_err(|err| StoreError::Io {
            path: temp.display().to_string(),
            reason: err.to_string(),
        })?;
        std::fs::rename(&temp, &self.path).map_err(|err| StoreError::Io {
            path: self.path.display().to_string(),
            reason: err.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CronStoreFile, StoreError};
    use crate::types::{CronJob, CronPayload, CronSchedule, CronStore};

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn a_missing_store_is_an_empty_store() {
        let dir = tempdir();
        let file = CronStoreFile::new(dir.path().join("jobs.json"));
        let store = file.load().expect("an empty store");
        assert!(store.jobs.is_empty());
    }

    #[test]
    fn a_store_round_trips() {
        let dir = tempdir();
        let file = CronStoreFile::new(dir.path().join("jobs.json"));
        let store = CronStore {
            version: 1,
            jobs: vec![CronJob::new(
                "nightly",
                CronSchedule::every(1_000),
                CronPayload::default(),
            )],
        };
        file.save(&store).expect("saved");
        let back = file.load().expect("loaded");
        assert_eq!(store, back);
    }

    #[test]
    fn the_parent_directory_is_created() {
        let dir = tempdir();
        let file = CronStoreFile::new(dir.path().join("nested/deeper/jobs.json"));
        file.save(&CronStore::default()).expect("saved");
        assert!(file.path().exists());
    }

    #[test]
    fn a_corrupt_store_is_reported_rather_than_reset() {
        // Resetting would delete every scheduled job, and the user would find
        // out when one did not fire.
        let dir = tempdir();
        let path = dir.path().join("jobs.json");
        std::fs::write(&path, "{ not json").expect("write");
        let file = CronStoreFile::new(&path);
        let error = file.load().unwrap_err();
        assert!(matches!(error, StoreError::Corrupt { .. }), "{error:?}");
    }

    #[test]
    fn the_written_file_is_valid_json_with_a_version() {
        let dir = tempdir();
        let path = dir.path().join("jobs.json");
        let file = CronStoreFile::new(&path);
        file.save(&CronStore::default()).expect("saved");
        let text = std::fs::read_to_string(&path).expect("read");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["version"], 1);
        assert!(value["jobs"].is_array());
    }
}
