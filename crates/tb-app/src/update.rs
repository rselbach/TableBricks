use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use rune::Waker;
use tb_update::feed::Origins;
use tb_update::{
    Config, Host, MacInstaller, Schedule, UpdateSnapshot, UpdateStatus, Updater,
};

#[derive(Clone, Debug)]
pub struct UpdateUiState {
    pub snapshot: UpdateSnapshot,
    pub running_version: String,
    pub notes_expanded: bool,
    pub manual_check_pending: bool,
    pub dismissed_os_warning: bool,
}

impl Default for UpdateUiState {
    fn default() -> Self {
        Self {
            snapshot: UpdateSnapshot::default(),
            running_version: option_env!("TABLEBRICKS_VERSION")
                .filter(|v| !v.is_empty())
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_owned(),
            notes_expanded: false,
            manual_check_pending: false,
            dismissed_os_warning: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum UpdateHostEvent {
    Changed(UpdateSnapshot),
    OpenUrl(String),
    Quit,
    RestartFailed(String),
}

fn wake_waker(waker: &Arc<Mutex<Option<Waker>>>) {
    if let Ok(guard) = waker.lock()
        && let Some(waker) = guard.as_ref()
    {
        waker();
    }
}

struct BridgeHost {
    event_tx: mpsc::Sender<UpdateHostEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    updater: Arc<Mutex<Option<Updater>>>,
}

impl BridgeHost {
    fn wake(&self) {
        wake_waker(&self.waker);
    }
}

impl Host for BridgeHost {
    fn changed(&self) {
        let snapshot = self
            .updater
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(Updater::snapshot));
        if let Some(snapshot) = snapshot
            && self.event_tx.send(UpdateHostEvent::Changed(snapshot)).is_ok()
        {
            self.wake();
        }
    }

    fn open_url(&self, url: &str) {
        if self
            .event_tx
            .send(UpdateHostEvent::OpenUrl(url.to_owned()))
            .is_ok()
        {
            self.wake();
        }
    }

    fn terminate(&self) {
        if self.event_tx.send(UpdateHostEvent::Quit).is_ok() {
            self.wake();
        }
    }
}

pub struct UpdateBridge {
    updater: Updater,
    event_tx: mpsc::Sender<UpdateHostEvent>,
    event_rx: mpsc::Receiver<UpdateHostEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    pub running_version: String,
}

impl UpdateBridge {
    pub fn start(runtime: &tokio::runtime::Handle) -> Option<Self> {
        let bundle = tb_update::install::detect_running_bundle()?;
        let public_key = tb_update::feed::verifying_key(tb_update::PUBLIC_KEY).ok()?;
        let state_dir = update_state_dir()?;
        let isolated = std::env::var_os("TABLEBRICKS_DATA_DIR").is_some();

        let (event_tx, event_rx) = mpsc::channel();
        let waker = Arc::new(Mutex::new(None));
        let updater_slot = Arc::new(Mutex::new(None));
        let host = Arc::new(BridgeHost {
            event_tx: event_tx.clone(),
            waker: Arc::clone(&waker),
            updater: Arc::clone(&updater_slot),
        });

        let installer = Arc::new(
            MacInstaller::new(bundle.path, bundle.build, bundle.os_version, Vec::new())
                .with_state_dir(state_dir.clone()),
        );
        let config = Config {
            feed_url: tb_update::FEED_URL.to_owned(),
            origins: Origins::github(),
            public_key,
            build: bundle.build,
            os_version: bundle.os_version,
            state_dir,
            background_checks: !isolated,
            automatic_default: true,
            schedule: Schedule::default(),
            user_agent: format!("TableBricks/{} (macos)", bundle.version),
        };

        let updater = Updater::start(config, installer, host, runtime).ok()?;
        if let Ok(mut guard) = updater_slot.lock() {
            *guard = Some(updater.clone());
        }

        Some(Self {
            updater,
            event_tx,
            event_rx,
            waker,
            running_version: bundle.version,
        })
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn snapshot(&self) -> UpdateSnapshot {
        self.updater.snapshot()
    }

    pub fn drain_events(&self) -> Vec<UpdateHostEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub fn check_now(&self) {
        self.updater.check_now();
    }

    pub fn set_automatic_checks(&self, enabled: bool) {
        self.updater.set_automatic_checks(enabled);
    }

    pub fn restart_to_update(&self) {
        let updater = self.updater.clone();
        let event_tx = self.event_tx.clone();
        let waker = Arc::clone(&self.waker);
        let spawned = std::thread::Builder::new()
            .name("tb-update-restart".to_owned())
            .spawn(move || {
                if !updater.restart_to_update() {
                    let snapshot = updater.snapshot();
                    let notice = match snapshot.status {
                        UpdateStatus::Failed(ref failure) => Some(UpdateStatus::failure_message(failure)),
                        UpdateStatus::Checking
                        | UpdateStatus::Downloading { .. }
                        | UpdateStatus::UpToDate
                        | UpdateStatus::Available { .. } => None,
                        UpdateStatus::Ready { .. } => Some(
                            "Couldn't restart automatically. Quit and reopen TableBricks to finish installing the update.".to_owned(),
                        ),
                        UpdateStatus::Idle
                        | UpdateStatus::Disabled
                        | UpdateStatus::Installing { .. } => {
                            Some("Couldn't restart to install the update. Try again.".to_owned())
                        }
                    };
                    drop(event_tx.send(UpdateHostEvent::Changed(snapshot)));
                    if let Some(message) = notice {
                        drop(event_tx.send(UpdateHostEvent::RestartFailed(message)));
                    }
                    wake_waker(&waker);
                }
            });
        if spawned.is_err() {
            drop(self.event_tx.send(UpdateHostEvent::Changed(self.updater.snapshot())));
            drop(self.event_tx.send(UpdateHostEvent::RestartFailed(
                "Couldn't restart to install the update. Try again.".to_owned(),
            )));
            wake_waker(&self.waker);
        }
    }

    pub fn install_on_quit(&self) -> bool {
        self.updater.install_on_quit()
    }

    pub fn open_download(&self) {
        self.updater.open_download();
    }

    pub fn open_notes(&self) {
        self.updater.open_notes();
    }
}

fn update_state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TABLEBRICKS_DATA_DIR") {
        return Some(PathBuf::from(dir).join("updates"));
    }
    tb_core::data_local_dir().map(|dir| dir.join("updates"))
}

pub fn manual_check_notice(status: &UpdateStatus) -> Option<(String, bool)> {
    match status {
        UpdateStatus::UpToDate => Some(("TableBricks is up to date.".to_owned(), false)),
        UpdateStatus::Ready { version, .. } => {
            Some((format!("TableBricks {version} is ready to install on restart."), false))
        }
        UpdateStatus::Available { version, .. } => {
            Some((format!("TableBricks {version} is available to download."), false))
        }
        UpdateStatus::Failed(failure) => Some((UpdateStatus::failure_message(failure), true)),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tb_update::feed::{OsVersion, Release};
    use tb_update::install::{ApplyError, InstallError, Staged};
    use tb_update::Installer;

    use super::*;

    struct NoopInstaller;

    impl Installer for NoopInstaller {
        fn replaceable(&self) -> bool {
            true
        }

        fn remove_leftovers(&self) {}

        fn stage(&self, _zip: &Path, _release: &Release) -> Result<Staged, InstallError> {
            Err(InstallError::Failed("unused".to_owned()))
        }

        fn apply(&self, _staged: &Staged, _relaunch: bool) -> Result<(), ApplyError> {
            Err(ApplyError::NotApplied(InstallError::Failed("unused".to_owned())))
        }

        fn discard(&self, _staged: &Staged) {}
    }

    #[test]
    fn restart_failure_emits_changed_and_restart_failed_and_wakes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let waker = Arc::new(Mutex::new(None));
        let updater_slot = Arc::new(Mutex::new(None));
        let host = Arc::new(BridgeHost {
            event_tx: event_tx.clone(),
            waker: Arc::clone(&waker),
            updater: Arc::clone(&updater_slot),
        });
        let config = Config {
            feed_url: "http://127.0.0.1:9/update.json".to_owned(),
            origins: Origins::github(),
            public_key: tb_update::feed::verifying_key(tb_update::PUBLIC_KEY).unwrap(),
            build: 1,
            os_version: OsVersion::parse("14.0").unwrap(),
            state_dir: dir.path().to_path_buf(),
            background_checks: false,
            automatic_default: false,
            schedule: Schedule::default(),
            user_agent: "TableBricks/test".to_owned(),
        };
        let updater = Updater::start(config, Arc::new(NoopInstaller), host, rt.handle()).unwrap();
        *updater_slot.lock().unwrap() = Some(updater.clone());

        let bridge = UpdateBridge {
            updater,
            event_tx,
            event_rx,
            waker,
            running_version: "0.6.8".to_owned(),
        };
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = Arc::clone(&woke);
        bridge.set_waker(Arc::new(move || woke_flag.store(true, Ordering::SeqCst)));

        bridge.restart_to_update();
        let mut events = Vec::new();
        for _ in 0..200 {
            events.extend(bridge.drain_events());
            if events.len() >= 2 && woke.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(woke.load(Ordering::SeqCst));
        assert!(matches!(events.first(), Some(UpdateHostEvent::Changed(_))));
        assert!(matches!(events.get(1), Some(UpdateHostEvent::RestartFailed(_))));
    }
}
