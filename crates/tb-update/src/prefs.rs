use std::fmt;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub(crate) enum PrefsLoadError {
    Io(std::io::Error),
    Corrupt(serde_json::Error),
}

impl fmt::Display for PrefsLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Corrupt(err) => write!(f, "corrupt preferences JSON: {err}"),
        }
    }
}

#[derive(Debug)]
pub(crate) enum PrefsError<E> {
    Io(std::io::Error),
    Corrupt(serde_json::Error),
    Rejected(E),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Prefs {
    pub(crate) automatic_checks: bool,
    #[serde(default)]
    pub(crate) last_check: Option<u64>,
    #[serde(default)]
    pub(crate) highest_build_seen: u64,
}

impl Prefs {
    pub(crate) fn fresh(automatic: bool) -> Self {
        Self {
            automatic_checks: automatic,
            last_check: None,
            highest_build_seen: 0,
        }
    }

    pub(crate) fn load_existing(file: &Path) -> Result<Option<Self>, PrefsLoadError> {
        match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(PrefsLoadError::Corrupt),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(PrefsLoadError::Io(err)),
        }
    }

    pub(crate) fn update_locked<E>(
        file: &Path,
        in_memory: &Self,
        change: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Result<Self, PrefsError<E>> {
        let _lock = lock_prefs(file).map_err(PrefsError::Io)?;
        let mut merged = match Self::load_existing(file) {
            Ok(Some(mut on_disk)) => {
                on_disk.highest_build_seen = on_disk.highest_build_seen.max(in_memory.highest_build_seen);
                on_disk.last_check = match (on_disk.last_check, in_memory.last_check) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                on_disk
            }
            Ok(None) => in_memory.clone(),
            Err(PrefsLoadError::Io(err)) => return Err(PrefsError::Io(err)),
            Err(PrefsLoadError::Corrupt(err)) => return Err(PrefsError::Corrupt(err)),
        };
        change(&mut merged).map_err(PrefsError::Rejected)?;
        merged.save(file).map_err(PrefsError::Io)?;
        Ok(merged)
    }

    pub(crate) fn save(&self, file: &Path) -> std::io::Result<()> {
        let parent = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".updater-")
            .suffix(".tmp")
            .tempfile_in(parent)?;
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        temporary.write_all(&json)?;
        temporary.as_file().sync_all()?;
        temporary.persist(file).map_err(|error| error.error)?;
        Ok(())
    }

    pub(crate) fn last_check_time(&self) -> Option<SystemTime> {
        self.last_check
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
    }

    pub(crate) fn set_last_check(&mut self, time: SystemTime) {
        self.last_check = time
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|since| since.as_secs());
    }
}

fn lock_prefs(file: &Path) -> std::io::Result<std::fs::File> {
    let parent = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut lock_name = file.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_name);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let lock_file = options.open(&lock_path)?;
    lock_file.lock()?;
    Ok(lock_file)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn prefs_round_trip_and_propagate_corrupt_lock_and_save_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("updates/updater.json");
        assert_eq!(Prefs::load_existing(&file).unwrap(), None);

        let mut prefs = Prefs::fresh(true);
        prefs.automatic_checks = false;
        prefs.highest_build_seen = 42;
        prefs.set_last_check(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        prefs.save(&file).unwrap();
        assert_eq!(Prefs::load_existing(&file).unwrap(), Some(prefs));

        std::fs::write(&file, b"Pierce Hawthorne").unwrap();
        assert!(matches!(Prefs::load_existing(&file), Err(PrefsLoadError::Corrupt(_))));
        assert!(matches!(
            Prefs::update_locked(&file, &Prefs::fresh(true), |p| {
                p.highest_build_seen = 99;
                Ok::<(), ()>(())
            }),
            Err(PrefsError::Corrupt(_))
        ));
        assert_eq!(std::fs::read(&file).unwrap(), b"Pierce Hawthorne");

        std::fs::write(&file, format!(r#"{{"automatic_checks":true,"last_check":{}}}"#, u64::MAX)).unwrap();
        assert_eq!(Prefs::load_existing(&file).unwrap().unwrap().last_check_time(), None);

        #[cfg(unix)]
        {
            let sym_dir = dir.path().join("sym");
            std::fs::create_dir(&sym_dir).unwrap();
            let sym_file = sym_dir.join("updater.json");
            let sym_target = sym_dir.join("real.lock");
            std::fs::write(&sym_target, b"").unwrap();
            let sym_lock = sym_dir.join("updater.json.lock");
            std::os::unix::fs::symlink(&sym_target, &sym_lock).unwrap();
            assert!(matches!(
                Prefs::update_locked(&sym_file, &Prefs::fresh(true), |_| Ok::<(), ()>(())),
                Err(PrefsError::Io(_))
            ));
            assert!(!sym_file.exists());
        }

        let dir_parent = dir.path().join("dir-target");
        std::fs::create_dir(&dir_parent).unwrap();
        let dir_target = dir_parent.join("updater.json");
        assert!(matches!(
            Prefs::update_locked(&dir_target, &Prefs::fresh(true), |_| {
                std::fs::create_dir(&dir_target).unwrap();
                Ok::<(), ()>(())
            }),
            Err(PrefsError::Io(_))
        ));
    }
}
