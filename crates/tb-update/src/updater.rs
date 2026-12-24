use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc as std_mpsc};
use std::time::{Duration, SystemTime};

use ed25519_dalek::VerifyingKey;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::feed::{self, Artifact, Decision, Install, Origins, OsVersion, Release};
use crate::install::{self, ApplyError, Expected, InstallError, Staged};
use crate::prefs::{Prefs, PrefsError};
use crate::status::{UpdateFailure, UpdateSnapshot, UpdateStatus};
use crate::transport::{TransferError, Transport};

/// Schedule controlling background checks and restart feed refresh timeouts.
#[derive(Debug, Clone, Copy)]
pub struct Schedule {
    pub launch_delay: Duration,
    pub interval: Duration,
    pub restart_refresh: Duration,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            launch_delay: Duration::from_secs(10),
            interval: Duration::from_secs(60 * 60),
            restart_refresh: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub feed_url: String,
    pub origins: Origins,
    pub public_key: VerifyingKey,
    pub build: u64,
    pub os_version: OsVersion,
    pub state_dir: PathBuf,
    pub background_checks: bool,
    pub automatic_default: bool,
    pub schedule: Schedule,
    pub user_agent: String,
}

/// UI host callbacks invoked by the updater worker.
pub trait Host: Send + Sync {
    fn changed(&self);
    fn open_url(&self, url: &str);
    fn terminate(&self);
}

pub trait Installer: Send + Sync {
    fn replaceable(&self) -> bool;
    fn bundle_path(&self) -> Option<PathBuf> {
        None
    }
    fn remove_leftovers(&self);
    fn stage(&self, zip: &Path, release: &Release) -> Result<Staged, InstallError>;
    fn apply(&self, staged: &Staged, relaunch: bool) -> Result<(), ApplyError>;
    fn discard(&self, staged: &Staged);
}

pub struct MacInstaller {
    bundle: PathBuf,
    build: u64,
    os_version: OsVersion,
    open_args: Vec<OsString>,
    state_dir: Option<PathBuf>,
}

impl MacInstaller {
    pub fn new(bundle: PathBuf, build: u64, os_version: OsVersion, open_args: Vec<OsString>) -> Self {
        Self {
            bundle,
            build,
            os_version,
            open_args,
            state_dir: None,
        }
    }

    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = Some(state_dir);
        self
    }
}

impl Installer for MacInstaller {
    fn replaceable(&self) -> bool {
        install::replaceable(&self.bundle)
    }

    fn bundle_path(&self) -> Option<PathBuf> {
        Some(std::fs::canonicalize(&self.bundle).unwrap_or_else(|_| self.bundle.clone()))
    }

    fn remove_leftovers(&self) {
        install::remove_leftovers(&self.bundle);
    }

    fn stage(&self, zip: &Path, release: &Release) -> Result<Staged, InstallError> {
        let expected = Expected::for_release(release, self.os_version, crate::CODE_REQUIREMENT);
        install::stage(zip, &self.bundle, &expected)
    }

    fn apply(&self, staged: &Staged, relaunch: bool) -> Result<(), ApplyError> {
        install::apply_with_diagnostics(
            staged,
            self.build,
            std::process::id(),
            &self.open_args,
            relaunch,
            self.state_dir.as_deref(),
        )
    }

    fn discard(&self, staged: &Staged) {
        install::discard(staged);
    }
}

enum Command {
    Check,
    Restart(std_mpsc::Sender<bool>),
}

struct StagedEntry {
    staged: Staged,
    notes_url: Option<String>,
    highlights: Vec<String>,
}

impl StagedEntry {
    fn ready_status(&self) -> UpdateStatus {
        UpdateStatus::Ready {
            version: self.staged.version().to_owned(),
            notes_url: self.notes_url.clone(),
            highlights: self.highlights.clone(),
        }
    }
}

struct State {
    status: UpdateStatus,
    prefs: Prefs,
    staged: Option<StagedEntry>,
    download_url: Option<String>,
    notes_url: Option<String>,
    stranded: bool,
    failed_build: Option<u64>,
}

impl State {
    fn is_locked_for_install(&self) -> bool {
        self.stranded || matches!(self.status, UpdateStatus::Installing { .. })
    }

    fn is_blocked(&self, allow_installing: bool) -> bool {
        self.stranded || (!allow_installing && matches!(self.status, UpdateStatus::Installing { .. }))
    }
}

struct Shared {
    state: Mutex<State>,
    prefs_write: Mutex<()>,
    prefs_file: PathBuf,
    host: Arc<dyn Host>,
    finished: AtomicUsize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_status(&self, status: UpdateStatus) {
        {
            let mut state = self.lock();
            if state.status == status {
                return;
            }
            state.status = status;
        }
        self.host.changed();
    }

    fn set_status_if_unlocked(&self, status: UpdateStatus) {
        {
            let mut state = self.lock();
            if state.is_locked_for_install() || state.status == status {
                return;
            }
            state.status = status;
        }
        self.host.changed();
    }

    fn update_prefs<E>(
        &self,
        change: impl FnOnce(&mut Prefs) -> Result<(), E>,
    ) -> Result<(), PrefsError<E>> {
        let _write = self.prefs_write.lock().unwrap_or_else(PoisonError::into_inner);
        let in_memory = self.lock().prefs.clone();
        let updated = Prefs::update_locked(&self.prefs_file, &in_memory, change)?;
        self.lock().prefs = updated;
        Ok(())
    }
}

/// Handle to the running background updater worker. Cheap to clone.
#[derive(Clone)]
pub struct Updater {
    shared: Arc<Shared>,
    installer: Arc<dyn Installer>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Updater {
    /// Spawns the serialized updater task on `runtime`.
    pub fn start(
        config: Config,
        installer: Arc<dyn Installer>,
        host: Arc<dyn Host>,
        runtime: &Handle,
    ) -> Result<Self, String> {
        let transport = Transport::new(config.origins.clone(), &config.user_agent)?;
        let prefs_file = config.state_dir.join("updater.json");
        let mut prefs = match Prefs::load_existing(&prefs_file) {
            Ok(Some(loaded)) => loaded,
            Ok(None) => Prefs::fresh(config.automatic_default),
            Err(err) => {
                eprintln!("tb-update: could not read {}: {err}", prefs_file.display());
                Prefs::fresh(config.automatic_default)
            }
        };
        prefs.highest_build_seen = prefs.highest_build_seen.max(config.build);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                status: UpdateStatus::Idle,
                prefs,
                staged: None,
                download_url: None,
                notes_url: None,
                stranded: false,
                failed_build: None,
            }),
            prefs_write: Mutex::new(()),
            prefs_file,
            host,
            finished: AtomicUsize::new(0),
        });
        let (commands, receiver) = mpsc::unbounded_channel();
        let worker = Worker {
            shared: shared.clone(),
            config,
            transport,
            installer: installer.clone(),
        };
        drop(runtime.spawn(worker.run(receiver)));
        Ok(Self {
            shared,
            installer,
            commands,
        })
    }

    pub fn snapshot(&self) -> UpdateSnapshot {
        let state = self.shared.lock();
        UpdateSnapshot {
            status: state.status.clone(),
            automatic: state.prefs.automatic_checks,
            last_check: state.prefs.last_check_time(),
        }
    }

    pub fn check_now(&self) {
        drop(self.commands.send(Command::Check));
    }

    /// Updates and persists the automatic-check preference.
    pub fn set_automatic_checks(&self, enabled: bool) {
        let saved = self.shared.update_prefs(|prefs| {
            prefs.automatic_checks = enabled;
            Ok::<(), std::convert::Infallible>(())
        });
        match saved {
            Ok(()) => self.shared.host.changed(),
            Err(PrefsError::Io(err)) => {
                eprintln!("tb-update: could not save update preferences: {err}");
            }
            Err(PrefsError::Corrupt(err)) => {
                eprintln!("tb-update: refusing to overwrite corrupt update preferences: {err}");
            }
            Err(PrefsError::Rejected(never)) => match never {},
        }
    }

    /// Claims a ready update, refreshes briefly for a newer release, swaps bundles, and relaunches.
    pub fn restart_to_update(&self) -> bool {
        {
            let mut state = self.shared.lock();
            let UpdateStatus::Ready { version, .. } = &state.status else {
                return false;
            };
            if state.staged.is_none() {
                return false;
            }
            state.status = UpdateStatus::Installing {
                version: version.clone(),
            };
        }
        self.shared.host.changed();
        let (reply, answer) = std_mpsc::channel();
        if self.commands.send(Command::Restart(reply)).is_err() {
            self.restore_after_restart_channel_failure();
            return false;
        }
        match answer.recv() {
            Ok(relaunching) => relaunching,
            Err(_) => {
                self.restore_after_restart_channel_failure();
                false
            }
        }
    }

    fn restore_after_restart_channel_failure(&self) {
        let restored = {
            let mut state = self.shared.lock();
            if matches!(state.status, UpdateStatus::Installing { .. }) {
                state.status = match state.staged.as_ref() {
                    Some(entry) => entry.ready_status(),
                    None => UpdateStatus::Failed(UpdateFailure::Install),
                };
                true
            } else {
                false
            }
        };
        if restored {
            self.shared.host.changed();
        }
    }

    /// Swaps a staged update into place without relaunching during normal app shutdown.
    pub fn install_on_quit(&self) -> bool {
        let entry = {
            let mut state = self.shared.lock();
            if state.stranded || matches!(state.status, UpdateStatus::Installing { .. }) {
                return false;
            }
            let Some(entry) = state.staged.take() else {
                return false;
            };
            state.status = UpdateStatus::Installing {
                version: entry.staged.version().to_owned(),
            };
            entry
        };
        match self.installer.apply(&entry.staged, false) {
            Ok(()) => true,
            Err(ApplyError::NotApplied(_)) => {
                self.installer.discard(&entry.staged);
                self.shared.set_status(UpdateStatus::Failed(UpdateFailure::Install));
                false
            }
            Err(ApplyError::Stranded { .. }) => {
                let mut state = self.shared.lock();
                state.stranded = true;
                state.staged = Some(entry);
                false
            }
        }
    }

    /// Opens the manual download URL when [`UpdateStatus::Available`] is active.
    pub fn open_download(&self) {
        let url = {
            let state = self.shared.lock();
            match state.status {
                UpdateStatus::Available { .. } => state.download_url.clone(),
                _ => None,
            }
        };
        if let Some(url) = url {
            self.shared.host.open_url(&url);
        }
    }

    pub fn open_notes(&self) {
        let url = {
            let state = self.shared.lock();
            match &state.status {
                UpdateStatus::Ready { notes_url, .. } | UpdateStatus::Available { notes_url, .. } => {
                    notes_url.clone()
                }
                _ => state.notes_url.clone(),
            }
        };
        if let Some(url) = url {
            self.shared.host.open_url(&url);
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    config: Config,
    transport: Transport,
    installer: Arc<dyn Installer>,
}

impl Worker {
    async fn run(self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let state_dir = self.config.state_dir.clone();
        let running_build = self.config.build;
        let bundle = self.installer.bundle_path();
        let cleaner = self.installer.clone();
        let relaunch_failure = tokio::task::spawn_blocking(move || match bundle.as_deref() {
            Some(path) => install::reconcile_relaunch_on_startup(&state_dir, path, running_build, || {
                cleaner.remove_leftovers();
            }),
            None => {
                cleaner.remove_leftovers();
                None
            }
        })
        .await
        .unwrap_or(None);

        if let Some(failure) = relaunch_failure {
            self.shared.set_status(UpdateStatus::Failed(UpdateFailure::RelaunchRecovery {
                version: failure.version,
                log_path: failure.log_path.display().to_string(),
            }));
        }

        let schedule = self.config.schedule;
        let mut next = Instant::now() + schedule.launch_delay;
        loop {
            let command = tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => command,
                    None => return,
                },
                () = tokio::time::sleep_until(next), if self.config.background_checks => {
                    next = Instant::now() + schedule.interval;
                    if !self.shared.lock().prefs.automatic_checks {
                        continue;
                    }
                    Command::Check
                }
            };
            match command {
                Command::Check => {
                    self.check().await;
                    next = Instant::now() + schedule.interval;
                }
                Command::Restart(reply) => {
                    let (relaunching, replacement) = self.restart().await;
                    let _receiver_closed = reply.send(relaunching);
                    if let Some(release) = replacement {
                        let outcome = self.act(&release, false).await;
                        self.settle_and_commit(outcome, false).await;
                    }
                }
            }
            self.shared.finished.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn check(&self) {
        {
            let mut state = self.shared.lock();
            if state.is_locked_for_install() {
                return;
            }
            state.status = UpdateStatus::Checking;
        }
        self.shared.host.changed();
        let outcome = match self.fetch().await {
            Ok(release) => self.act(&release, false).await,
            Err(failure) => Err(failure),
        };
        self.settle_and_commit(outcome, false).await;
    }

    async fn discard_staged(&self, staged: Option<StagedEntry>) {
        if let Some(entry) = staged {
            let installer = self.installer.clone();
            drop(tokio::task::spawn_blocking(move || installer.discard(&entry.staged)).await);
        }
    }

    async fn settle_and_commit(
        &self,
        outcome: Result<Option<UpdateStatus>, UpdateFailure>,
        allow_installing: bool,
    ) {
        let outcome = match outcome {
            Ok(Some(status)) => Ok(status),
            Ok(None) => return,
            Err(failure) => Err(failure),
        };
        let (changed, dropped) = {
            let mut state = self.shared.lock();
            if state.is_blocked(allow_installing) {
                return;
            }
            let (next_status, dropped) = match state.staged.as_ref().map(StagedEntry::ready_status) {
                None => {
                    if matches!(outcome, Ok(UpdateStatus::Ready { .. })) {
                        return;
                    }
                    (outcome.unwrap_or_else(UpdateStatus::Failed), None)
                }
                Some(ready_status) => match outcome {
                    Ok(status @ (UpdateStatus::UpToDate | UpdateStatus::Available { .. })) => {
                        (status, state.staged.take())
                    }
                    Ok(UpdateStatus::Ready { .. }) => (ready_status, None),
                    Ok(_) | Err(_) => (ready_status, None),
                },
            };
            let changed = state.status != next_status;
            if changed {
                state.status = next_status;
            }
            (changed, dropped)
        };
        self.discard_staged(dropped).await;
        if changed {
            self.shared.host.changed();
        }
    }

    async fn fetch(&self) -> Result<Release, UpdateFailure> {
        let bytes = self
            .transport
            .fetch_feed(&self.config.feed_url)
            .await
            .map_err(|_| UpdateFailure::Check)?;
        let release = feed::open(&bytes, &self.config.public_key, &self.config.origins)
            .map_err(|_| UpdateFailure::Untrusted)?;
        if release.is_expired_at(SystemTime::now()) {
            return Err(UpdateFailure::Untrusted);
        }
        let shared = self.shared.clone();
        let build = release.build;
        let min_build = self.config.build;
        tokio::task::spawn_blocking(move || {
            shared.update_prefs(|prefs| {
                let floor = prefs.highest_build_seen.max(min_build);
                if build < floor {
                    return Err(UpdateFailure::Untrusted);
                }
                prefs.highest_build_seen = build;
                prefs.set_last_check(SystemTime::now());
                Ok(())
            })
        })
        .await
        .map_err(|_| UpdateFailure::Check)?
        .map_err(|err| match err {
            PrefsError::Rejected(failure) => failure,
            PrefsError::Corrupt(err) => {
                eprintln!("tb-update: corrupt update preferences: {err}");
                UpdateFailure::Untrusted
            }
            PrefsError::Io(err) => {
                eprintln!("tb-update: could not update preferences: {err}");
                UpdateFailure::Check
            }
        })?;
        Ok(release)
    }

    fn install(&self) -> Install {
        Install {
            build: self.config.build,
            os_version: self.config.os_version,
            replaceable: self.installer.replaceable(),
        }
    }

    async fn act(
        &self,
        release: &Release,
        allow_installing: bool,
    ) -> Result<Option<UpdateStatus>, UpdateFailure> {
        let install = self.install();
        match feed::decide(release, &install) {
            Decision::UpToDate => {
                if self.shared.lock().is_blocked(allow_installing) {
                    return Ok(None);
                }
                let downloads = self.config.state_dir.join("downloads");
                drop(tokio::task::spawn_blocking(move || prune(&downloads, None)).await);
                Ok(Some(UpdateStatus::UpToDate))
            }
            Decision::RequiresNewerOs { minimum_os } => Err(UpdateFailure::RequiresNewerOs {
                version: release.version.clone(),
                minimum_os,
            }),
            Decision::DownloadOnly(artifact) => {
                {
                    let mut state = self.shared.lock();
                    if state.is_blocked(allow_installing) {
                        return Ok(None);
                    }
                    state.download_url = Some(artifact.url.clone());
                    state.notes_url = release.notes_url.clone();
                }
                Ok(Some(UpdateStatus::Available {
                    version: release.version.clone(),
                    download_url: artifact.url,
                    notes_url: release.notes_url.clone(),
                    highlights: release.highlights.clone(),
                }))
            }
            Decision::Install(artifact) => {
                let result = self.download_and_stage(release, &artifact).await;
                let mut state = self.shared.lock();
                if !state.is_locked_for_install() {
                    state.failed_build = result.is_err().then_some(release.build);
                }
                result
            }
        }
    }

    async fn download_and_stage(
        &self,
        release: &Release,
        artifact: &Artifact,
    ) -> Result<Option<UpdateStatus>, UpdateFailure> {
        let ready = UpdateStatus::Ready {
            version: release.version.clone(),
            notes_url: release.notes_url.clone(),
            highlights: release.highlights.clone(),
        };
        {
            let state = self.shared.lock();
            if state.is_locked_for_install() {
                return Ok(None);
            }
            let already = state
                .staged
                .as_ref()
                .is_some_and(|entry| entry.staged.build() == release.build);
            if already {
                return Ok(Some(ready));
            }
        }
        let downloads = self.config.state_dir.join("downloads");
        let prune_dir = downloads.clone();
        let keep_sha = artifact.sha256.clone();
        drop(tokio::task::spawn_blocking(move || prune(&prune_dir, Some(&keep_sha))).await);

        let shared = self.shared.clone();
        let version = release.version.clone();
        let size = artifact.size.max(1);
        let shown = AtomicU8::new(u8::MAX);
        let progress = move |written: u64| {
            let percent = u8::try_from(written.saturating_mul(100) / size).unwrap_or(100);
            if shown.swap(percent, Ordering::Relaxed) != percent {
                shared.set_status_if_unlocked(UpdateStatus::Downloading {
                    version: version.clone(),
                    percent,
                });
            }
        };
        progress(0);
        let (zip, _download_lock) = self
            .transport
            .download_locked(artifact, &downloads, &progress)
            .await
            .map_err(|error| match error {
                TransferError::Mismatch(_) => UpdateFailure::Verify,
                TransferError::Network(_) | TransferError::Http(_) | TransferError::Io(_) => {
                    UpdateFailure::Download
                }
            })?;
        if self.shared.lock().is_locked_for_install() {
            return Ok(None);
        }
        let installer = self.installer.clone();
        let archive = zip.clone();
        let owned = release.clone();
        let staged = tokio::task::spawn_blocking(move || installer.stage(&archive, &owned))
            .await
            .unwrap_or_else(|error| Err(InstallError::Failed(error.to_string())));
        if staged.is_err() {
            drop(tokio::fs::remove_file(&zip).await);
        }
        let staged = staged.map_err(|error| match error {
            InstallError::Rejected(_) => UpdateFailure::Verify,
            InstallError::Failed(_) => UpdateFailure::Install,
        })?;
        let new_entry = StagedEntry {
            staged,
            notes_url: release.notes_url.clone(),
            highlights: release.highlights.clone(),
        };
        let (discard, locked_out) = {
            let mut state = self.shared.lock();
            if state.is_locked_for_install() {
                (Some(new_entry), true)
            } else {
                state.notes_url = release.notes_url.clone();
                (state.staged.replace(new_entry), false)
            }
        };
        self.discard_staged(discard).await;
        if locked_out {
            Ok(None)
        } else {
            Ok(Some(ready))
        }
    }

    fn replaces(&self, release: &Release, staged: &Staged) -> bool {
        release.build > staged.build()
            && self.shared.lock().failed_build != Some(release.build)
            && matches!(feed::decide(release, &self.install()), Decision::Install(_))
    }

    async fn restart(&self) -> (bool, Option<Release>) {
        let staged = {
            let state = self.shared.lock();
            match (&state.status, &state.staged) {
                (UpdateStatus::Installing { .. }, Some(entry)) => entry.staged.clone(),
                _ => return (false, None),
            }
        };
        if let Ok(Ok(release)) = tokio::time::timeout(self.config.schedule.restart_refresh, self.fetch()).await {
            if matches!(
                feed::decide(&release, &self.install()),
                Decision::UpToDate | Decision::DownloadOnly(_)
            ) {
                let outcome = self.act(&release, true).await;
                self.settle_and_commit(outcome, true).await;
                return (false, None);
            }
            if self.replaces(&release, &staged) {
                self.shared.set_status(UpdateStatus::Checking);
                return (false, Some(release));
            }
        }
        let applying = self.installer.clone();
        let target = staged.clone();
        let applied = tokio::task::spawn_blocking(move || applying.apply(&target, true))
            .await
            .unwrap_or_else(|error| Err(ApplyError::NotApplied(InstallError::Failed(error.to_string()))));
        let failure = match applied {
            Ok(()) => {
                self.shared.host.terminate();
                return (true, None);
            }
            Err(ApplyError::NotApplied(error)) => {
                let dropped = self.shared.lock().staged.take();
                self.discard_staged(dropped).await;
                match error {
                    InstallError::Rejected(_) => UpdateFailure::Verify,
                    InstallError::Failed(_) => UpdateFailure::Install,
                }
            }
            Err(ApplyError::Stranded { .. }) => {
                self.shared.lock().stranded = true;
                UpdateFailure::Relaunch {
                    version: staged.version().to_owned(),
                }
            }
        };
        self.shared.set_status(UpdateStatus::Failed(failure));
        (false, None)
    }
}

fn prune(downloads: &Path, keep: Option<&str>) {
    prune_with(downloads, keep, |_| {});
}

fn prune_with(downloads: &Path, keep: Option<&str>, mut on_remove: impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(downloads) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.ends_with(".lock") {
            continue;
        }
        if keep.is_some_and(|keep| name_str.starts_with(keep)) {
            continue;
        }
        let path = entry.path();
        let _lock = if name_str.ends_with(".download") {
            let lock_path = crate::transport::download_lock_path(&path);
            match crate::transport::try_lock_download(&lock_path) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) | Err(_) => continue,
            }
        } else {
            None
        };
        on_remove(&path);
        drop(std::fs::remove_file(&path));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::feed::{CHANNEL, KIND_APP_ZIP, KIND_DMG, SCHEMA};
    use crate::transport::tests::{Behavior, Server, artifact_for};

    const ZIP_PATH: &str = "/releases/v0.2.0/TableBricks.zip";
    const DMG_PATH: &str = "/releases/v0.2.0/TableBricks.dmg";

    #[derive(Default)]
    struct FakeHost {
        changes: AtomicUsize,
        opened: Mutex<Vec<String>>,
        terminated: AtomicUsize,
    }

    impl Host for FakeHost {
        fn changed(&self) {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }

        fn open_url(&self, url: &str) {
            self.opened.lock().unwrap().push(url.to_owned());
        }

        fn terminate(&self) {
            self.terminated.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct StageGate {
        entered: std_mpsc::Sender<()>,
        release: std_mpsc::Receiver<()>,
    }

    struct FakeInstaller {
        replaceable: bool,
        bundle_path: Option<PathBuf>,
        stage_error: Mutex<Option<InstallError>>,
        apply_error: Mutex<Option<ApplyError>>,
        stage_gate: Mutex<Option<StageGate>>,
        discard_gate: Mutex<Option<StageGate>>,
        log: Mutex<Vec<String>>,
    }

    impl FakeInstaller {
        fn new(replaceable: bool) -> Self {
            Self {
                replaceable,
                bundle_path: Some(PathBuf::from("/Applications/TableBricks.app")),
                stage_error: Mutex::new(None),
                apply_error: Mutex::new(None),
                stage_gate: Mutex::new(None),
                discard_gate: Mutex::new(None),
                log: Mutex::new(Vec::new()),
            }
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Installer for FakeInstaller {
        fn replaceable(&self) -> bool {
            self.replaceable
        }

        fn bundle_path(&self) -> Option<PathBuf> {
            self.bundle_path.clone()
        }

        fn remove_leftovers(&self) {
            self.log.lock().unwrap().push("clean".to_owned());
        }

        fn stage(&self, zip: &Path, release: &Release) -> Result<Staged, InstallError> {
            let bytes = std::fs::read(zip).unwrap();
            self.log
                .lock()
                .unwrap()
                .push(format!("stage {} {}", release.build, bytes.len()));
            if let Some(gate) = self.stage_gate.lock().unwrap().take() {
                gate.entered.send(()).unwrap();
                gate.release.recv().unwrap();
            }
            if let Some(error) = self.stage_error.lock().unwrap().take() {
                return Err(error);
            }
            Ok(Staged::detached(
                PathBuf::from(format!("/Applications/.tablebricks-update-{}", release.build)),
                PathBuf::from("/Applications/TableBricks.app"),
                Expected::for_release(release, OsVersion::parse("14.0").unwrap(), "anything"),
            ))
        }

        fn apply(&self, staged: &Staged, relaunch: bool) -> Result<(), ApplyError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("apply {} {relaunch}", staged.build()));
            match self.apply_error.lock().unwrap().take() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }

        fn discard(&self, staged: &Staged) {
            self.log.lock().unwrap().push(format!("discard {}", staged.build()));
            let gate = self.discard_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.entered.send(()).unwrap();
                gate.release.recv().unwrap();
            }
        }
    }

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[9; 32])
    }

    fn zip_body(build: u64) -> Vec<u8> {
        format!("Troy Barnes and Abed Nadir update {build}")
            .into_bytes()
            .repeat(1000)
    }

    struct Fixture {
        server: Server,
        host: Arc<FakeHost>,
        installer: Arc<FakeInstaller>,
        updater: Updater,
        config: Config,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        async fn new(build: u64, replaceable: bool) -> Self {
            Self::with(build, replaceable, false, tempfile::tempdir().unwrap()).await
        }

        async fn with(build: u64, replaceable: bool, background_checks: bool, dir: tempfile::TempDir) -> Self {
            let schedule = Schedule {
                launch_delay: Duration::from_millis(50),
                interval: Duration::from_secs(3600),
                restart_refresh: Duration::from_secs(5),
            };
            Self::scheduled(build, replaceable, background_checks, dir, schedule).await
        }

        async fn scheduled(
            build: u64,
            replaceable: bool,
            background_checks: bool,
            dir: tempfile::TempDir,
            schedule: Schedule,
        ) -> Self {
            let server = Server::start().await;
            server.put(ZIP_PATH, Vec::new(), Behavior::Serve);
            server.put(DMG_PATH, b"dmg".to_vec(), Behavior::Serve);
            let fixture_host = Arc::new(FakeHost::default());
            let installer = Arc::new(FakeInstaller::new(replaceable));
            let config = Config {
                feed_url: server.url("/update.json"),
                origins: server.origins(),
                public_key: signing_key().verifying_key(),
                build,
                os_version: OsVersion::parse("14.0").unwrap(),
                state_dir: dir.path().to_path_buf(),
                background_checks,
                automatic_default: true,
                schedule,
                user_agent: "TableBricks/test".to_owned(),
            };
            let updater = Updater::start(config.clone(), installer.clone(), fixture_host.clone(), &Handle::current())
                .unwrap();
            Self {
                server,
                host: fixture_host,
                installer,
                updater,
                config,
                _dir: dir,
            }
        }

        fn publish(&self, build: u64) {
            self.publish_signed_with_expiry(build, &signing_key(), None);
        }

        fn publish_signed(&self, build: u64, key: &SigningKey) {
            self.publish_signed_with_expiry(build, key, None);
        }

        fn publish_with_expiry(&self, build: u64, expires_at: Option<&str>) {
            self.publish_signed_with_expiry(build, &signing_key(), expires_at);
        }

        fn publish_signed_with_expiry(&self, build: u64, key: &SigningKey, expires_at: Option<&str>) {
            self.server.replace_body(ZIP_PATH, zip_body(build));
            let mut zip = artifact_for(&self.server, ZIP_PATH, &zip_body(build));
            zip.kind = KIND_APP_ZIP.to_owned();
            let mut dmg = artifact_for(&self.server, DMG_PATH, b"dmg");
            dmg.kind = KIND_DMG.to_owned();
            let release = Release {
                schema: SCHEMA,
                app: crate::BUNDLE_ID.to_owned(),
                channel: CHANNEL.to_owned(),
                version: format!("0.2.{build}"),
                build,
                published_at: "2026-11-26T12:00:00Z".to_owned(),
                expires_at: expires_at.map(str::to_owned),
                notes_url: Some("https://github.com/rselbach/TableBricks/releases/tag/v0.2.0".to_owned()),
                highlights: vec!["Faster Greendale grid scrolling".to_owned()],
                artifacts: vec![zip, dmg],
            };
            self.server
                .put("/update.json", feed::seal(&release, key), Behavior::Serve);
        }

        async fn finish(&self, send: impl FnOnce(&Updater)) -> UpdateStatus {
            let before = self.updater.shared.finished.load(Ordering::SeqCst);
            send(&self.updater);
            for _ in 0..500 {
                if self.updater.shared.finished.load(Ordering::SeqCst) > before {
                    return self.updater.snapshot().status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("command never finished");
        }

        async fn check(&self) -> UpdateStatus {
            self.finish(Updater::check_now).await
        }

        async fn restart(&self) -> bool {
            let updater = self.updater.clone();
            tokio::task::spawn_blocking(move || updater.restart_to_update())
                .await
                .unwrap()
        }

        async fn settle(&self, done: impl Fn(&UpdateStatus) -> bool) -> UpdateStatus {
            for _ in 0..500 {
                let status = self.updater.snapshot().status;
                if done(&status) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("status stuck at {:?}", self.updater.snapshot().status);
        }

        fn logged(&self, prefix: &str) -> Vec<String> {
            self.installer
                .log()
                .into_iter()
                .filter(|line| line.starts_with(prefix))
                .collect()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_newer_release_downloads_stages_and_restarts() {
        let fixture = Fixture::new(41, true).await;
        fixture.publish(42);
        let status = fixture.check().await;
        assert_eq!(
            status,
            UpdateStatus::Ready {
                version: "0.2.42".to_owned(),
                notes_url: Some("https://github.com/rselbach/TableBricks/releases/tag/v0.2.0".to_owned()),
                highlights: vec!["Faster Greendale grid scrolling".to_owned()],
            }
        );
        assert!(fixture.updater.snapshot().last_check.is_some());

        fixture.updater.open_notes();
        assert_eq!(
            *fixture.host.opened.lock().unwrap(),
            vec!["https://github.com/rselbach/TableBricks/releases/tag/v0.2.0"]
        );

        assert!(fixture.restart().await);
        assert_eq!(
            fixture.updater.snapshot().status,
            UpdateStatus::Installing {
                version: "0.2.42".to_owned()
            }
        );
        assert_eq!(fixture.host.terminated.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.installer.log().last().map(String::as_str), Some("apply 42 true"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn install_on_quit_swaps_without_relaunching() {
        let fixture = Fixture::new(41, true).await;
        fixture.publish(42);
        assert!(matches!(fixture.check().await, UpdateStatus::Ready { .. }));
        assert!(fixture.updater.install_on_quit());
        assert_eq!(fixture.host.terminated.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.installer.log().last().map(String::as_str), Some("apply 42 false"));
        assert!(!fixture.updater.install_on_quit());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_only_install_offers_download() {
        let fixture = Fixture::new(41, false).await;
        fixture.publish(42);
        let status = fixture.check().await;
        assert_eq!(
            status,
            UpdateStatus::Available {
                version: "0.2.42".to_owned(),
                download_url: fixture.server.url(DMG_PATH),
                notes_url: Some("https://github.com/rselbach/TableBricks/releases/tag/v0.2.0".to_owned()),
                highlights: vec!["Faster Greendale grid scrolling".to_owned()],
            }
        );
        fixture.updater.open_download();
        assert_eq!(*fixture.host.opened.lock().unwrap(), vec![fixture.server.url(DMG_PATH)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn staged_update_survives_failed_checks_and_replays() {
        let fixture = Fixture::new(41, true).await;
        fixture.publish(42);
        assert!(matches!(fixture.check().await, UpdateStatus::Ready { .. }));

        fixture.server.put("/update.json", Vec::new(), Behavior::Fail);
        assert!(matches!(fixture.check().await, UpdateStatus::Ready { .. }));

        fixture.publish(40);
        assert!(matches!(fixture.check().await, UpdateStatus::Ready { .. }));

        fixture.publish(43);
        assert!(matches!(
            fixture.check().await,
            UpdateStatus::Ready { ref version, .. } if version == "0.2.43"
        ));
        assert_eq!(fixture.logged("discard"), ["discard 42"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_refreshes_for_newer_release_and_handles_stranded_swap() {
        let fixture = Fixture::new(41, true).await;
        fixture.publish(42);
        fixture.check().await;

        fixture.publish(43);
        assert!(!fixture.restart().await);
        let settled = fixture
            .settle(|s| matches!(s, UpdateStatus::Ready { version, .. } if version == "0.2.43"))
            .await;
        assert!(matches!(settled, UpdateStatus::Ready { version, .. } if version == "0.2.43"));

        *fixture.installer.apply_error.lock().unwrap() = Some(ApplyError::Stranded {
            previous: PathBuf::from("/Applications/.tablebricks-update-43/TableBricks.app"),
            why: "no launcher".to_owned(),
        });
        assert!(!fixture.restart().await);
        assert_eq!(
            fixture.updater.snapshot().status,
            UpdateStatus::Failed(UpdateFailure::Relaunch {
                version: "0.2.43".to_owned()
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downgrade_and_bad_signature_are_refused() {
        let fixture = Fixture::new(42, true).await;
        fixture.publish(41);
        assert_eq!(fixture.check().await, UpdateStatus::Failed(UpdateFailure::Untrusted));

        fixture.publish_signed(43, &SigningKey::from_bytes(&[8; 32]));
        assert_eq!(fixture.check().await, UpdateStatus::Failed(UpdateFailure::Untrusted));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relaunch_reuses_cached_archive_and_restart_does_not_wait_on_hanging_download() {
        let fixture = Fixture::new(41, true).await;
        fixture.publish(42);
        assert!(matches!(fixture.check().await, UpdateStatus::Ready { .. }));
        assert_eq!(fixture.server.requests(ZIP_PATH).len(), 1);

        let relaunched = Updater::start(
            fixture.config.clone(),
            fixture.installer.clone(),
            fixture.host.clone(),
            &Handle::current(),
        )
        .unwrap();
        let before = relaunched.shared.finished.load(Ordering::SeqCst);
        relaunched.check_now();
        for _ in 0..500 {
            if relaunched.shared.finished.load(Ordering::SeqCst) > before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fixture.server.requests(ZIP_PATH).len(), 1);

        fixture.publish(43);
        fixture.server.behave(ZIP_PATH, Behavior::Hang);
        let replied = tokio::time::timeout(Duration::from_secs(5), fixture.restart()).await;
        assert_eq!(replied, Ok(false));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn background_checks_run_on_launch_and_repeat_on_interval() {
        assert_eq!(Schedule::default().launch_delay, Duration::from_secs(10));
        assert_eq!(Schedule::default().interval, Duration::from_secs(60 * 60));

        let schedule = Schedule {
            launch_delay: Duration::from_millis(50),
            interval: Duration::from_millis(100),
            restart_refresh: Duration::from_secs(5),
        };
        let fixture = Fixture::scheduled(41, true, true, tempfile::tempdir().unwrap(), schedule).await;
        fixture.publish(41);

        for _ in 0..500 {
            if fixture.updater.shared.finished.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fixture.updater.shared.finished.load(Ordering::SeqCst) >= 1);
        assert_eq!(fixture.updater.snapshot().status, UpdateStatus::UpToDate);
        assert_eq!(fixture.server.requests("/update.json").len(), 1);

        fixture.publish(42);
        for _ in 0..500 {
            if fixture.updater.shared.finished.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fixture.updater.shared.finished.load(Ordering::SeqCst) >= 2);
        assert!(matches!(
            fixture.updater.snapshot().status,
            UpdateStatus::Ready { ref version, .. } if version == "0.2.42"
        ));
        assert!(fixture.server.requests("/update.json").len() >= 2);

        fixture.updater.set_automatic_checks(false);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let count = fixture.server.requests("/update.json").len();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(fixture.server.requests("/update.json").len(), count);
    }

    #[test]
    fn prune_skips_locked_downloads_and_removes_unlocked_ones() {
        let dir = tempfile::tempdir().unwrap();
        let locked_dl = dir.path().join("aaaa.download");
        let unlocked_dl = dir.path().join("bbbb.download");
        let kept_dl = dir.path().join("cccc.download");
        std::fs::write(&locked_dl, b"in-flight").unwrap();
        std::fs::write(&unlocked_dl, b"stale").unwrap();
        std::fs::write(&kept_dl, b"keep-me").unwrap();

        let locked_lock = crate::transport::download_lock_path(&locked_dl);
        let guard = crate::transport::try_lock_download(&locked_lock)
            .unwrap()
            .expect("lock acquired");

        let mut removed_while_locked = Vec::new();
        prune_with(dir.path(), Some("cccc"), |path| {
            let lock_path = crate::transport::download_lock_path(path);
            let contended = crate::transport::try_lock_download(&lock_path).unwrap();
            assert!(
                contended.is_none(),
                "download lock must remain held across removal of {}",
                path.display()
            );
            removed_while_locked.push(path.to_path_buf());
        });

        assert_eq!(removed_while_locked, vec![unlocked_dl.clone()]);
        assert!(locked_dl.exists(), "locked download must not be pruned");
        assert!(!unlocked_dl.exists(), "unlocked download must be pruned");
        assert!(kept_dl.exists(), "kept download must not be pruned");
        assert!(locked_lock.exists(), "lock file must not be removed");
        drop(guard);

        prune(dir.path(), Some("cccc"));
        assert!(!locked_dl.exists(), "released download should now prune");
        assert!(locked_lock.exists(), "lock file stays intact");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn startup_reports_unrecovered_relaunch_failure_and_clears_after_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let primary_bundle = PathBuf::from("/Applications/TableBricks.app");
        let log_path = dir.path().join("relaunch-test-42.log");
        let marker_path = install::relaunch_marker_path(dir.path(), &primary_bundle);
        let marker = install::RelaunchFailure {
            version: "0.2.42".to_owned(),
            build: 42,
            installed: primary_bundle.clone(),
            backup_path: PathBuf::from("/Applications/.tablebricks-update-42/unpack/TableBricks.app"),
            log_path: log_path.clone(),
            reason: "open failed".to_owned(),
        };
        std::fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();

        let other_host = Arc::new(FakeHost::default());
        let mut other_installer = FakeInstaller::new(true);
        other_installer.bundle_path = Some(PathBuf::from("/Applications/TableBricks-Copy.app"));
        let other_installer = Arc::new(other_installer);
        let other_config = Config {
            feed_url: "http://127.0.0.1:9/update.json".to_owned(),
            origins: Origins::github(),
            public_key: signing_key().verifying_key(),
            build: 42,
            os_version: OsVersion::parse("14.0").unwrap(),
            state_dir: dir.path().to_path_buf(),
            background_checks: false,
            automatic_default: true,
            schedule: Schedule::default(),
            user_agent: "TableBricks/test".to_owned(),
        };
        let other_updater = Updater::start(
            other_config,
            other_installer.clone(),
            other_host,
            &Handle::current(),
        )
        .unwrap();
        for _ in 0..200 {
            if !other_installer.log().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(other_installer.log(), ["clean"]);
        assert!(marker_path.exists());
        drop(other_updater);

        let old_dir = tempfile::tempdir().unwrap();
        let old_marker_path = install::relaunch_marker_path(old_dir.path(), &primary_bundle);
        let old_log_path = old_dir.path().join("relaunch-test-42.log");
        let old_marker = install::RelaunchFailure {
            log_path: old_log_path.clone(),
            ..marker.clone()
        };
        std::fs::write(&old_marker_path, serde_json::to_vec(&old_marker).unwrap()).unwrap();
        let old_fixture = Fixture::with(41, true, false, old_dir).await;
        let status = old_fixture
            .settle(|s| matches!(s, UpdateStatus::Failed(UpdateFailure::RelaunchRecovery { .. })))
            .await;
        assert_eq!(
            status,
            UpdateStatus::Failed(UpdateFailure::RelaunchRecovery {
                version: "0.2.42".to_owned(),
                log_path: old_log_path.display().to_string(),
            })
        );
        assert!(
            old_fixture.logged("clean").is_empty(),
            "leftover backup must not be deleted on failed relaunch startup"
        );
        assert!(old_marker_path.exists());

        old_fixture.publish(42);
        assert!(matches!(old_fixture.check().await, UpdateStatus::Ready { .. }));

        let new_fixture = Fixture::with(42, true, false, dir).await;
        for _ in 0..200 {
            if !new_fixture.logged("clean").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(new_fixture.logged("clean"), ["clean"]);
        assert!(!marker_path.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expired_feed_corrupt_prefs_and_lock_errors_fail_closed() {
        let fixture = Fixture::new(41, true).await;
        fixture.publish_with_expiry(42, Some("2026-11-26T12:00:01Z"));
        assert_eq!(fixture.check().await, UpdateStatus::Failed(UpdateFailure::Untrusted));
        assert_eq!(fixture.updater.snapshot().last_check, None);
        assert_eq!(fixture.updater.shared.lock().prefs.highest_build_seen, 41);

        let prefs_path = fixture.config.state_dir.join("updater.json");
        std::fs::write(&prefs_path, b"corrupt greendale json").unwrap();
        fixture.publish(42);
        assert_eq!(fixture.check().await, UpdateStatus::Failed(UpdateFailure::Untrusted));
        assert_eq!(std::fs::read(&prefs_path).unwrap(), b"corrupt greendale json");

        #[cfg(unix)]
        {
            let sym_fixture = Fixture::new(41, true).await;
            let lock_path = sym_fixture.config.state_dir.join("updater.json.lock");
            let target = sym_fixture.config.state_dir.join("decoy.lock");
            std::fs::write(&target, b"").unwrap();
            std::os::unix::fs::symlink(&target, &lock_path).unwrap();
            sym_fixture.publish(42);
            assert_eq!(sym_fixture.check().await, UpdateStatus::Failed(UpdateFailure::Check));

            let changes_before = sym_fixture.host.changes.load(Ordering::SeqCst);
            sym_fixture.updater.set_automatic_checks(false);
            assert!(sym_fixture.updater.snapshot().automatic);
            assert_eq!(sym_fixture.host.changes.load(Ordering::SeqCst), changes_before);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn install_on_quit_and_stranded_win_against_in_flight_staging() {
        // 1. Successful install_on_quit while build 43 is paused in stage().
        let fixture = Fixture::new(41, true).await;
        fixture.publish(42);
        assert!(matches!(fixture.check().await, UpdateStatus::Ready { .. }));

        let (entered_tx, entered_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        *fixture.installer.stage_gate.lock().unwrap() = Some(StageGate {
            entered: entered_tx,
            release: release_rx,
        });
        fixture.publish(43);
        let before = fixture.updater.shared.finished.load(Ordering::SeqCst);
        fixture.updater.check_now();
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();

        assert!(fixture.updater.install_on_quit());
        assert_eq!(
            fixture.updater.snapshot().status,
            UpdateStatus::Installing {
                version: "0.2.42".to_owned()
            }
        );
        fixture
            .updater
            .shared
            .set_status_if_unlocked(UpdateStatus::Downloading {
                version: "0.2.43".to_owned(),
                percent: 99,
            });
        assert_eq!(
            fixture.updater.snapshot().status,
            UpdateStatus::Installing {
                version: "0.2.42".to_owned()
            }
        );

        release_tx.send(()).unwrap();
        let mut finished = false;
        for _ in 0..500 {
            if fixture.updater.shared.finished.load(Ordering::SeqCst) > before {
                finished = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(finished, "case 1 worker never finished");
        assert_eq!(
            fixture.updater.snapshot().status,
            UpdateStatus::Installing {
                version: "0.2.42".to_owned()
            }
        );
        assert_eq!(fixture.logged("discard"), ["discard 43"]);

        // 2. Stranded install_on_quit while build 43 is paused in stage().
        let stranded_fixture = Fixture::new(41, true).await;
        stranded_fixture.publish(42);
        assert!(matches!(stranded_fixture.check().await, UpdateStatus::Ready { .. }));

        let (entered_tx2, entered_rx2) = std_mpsc::channel();
        let (release_tx2, release_rx2) = std_mpsc::channel();
        *stranded_fixture.installer.stage_gate.lock().unwrap() = Some(StageGate {
            entered: entered_tx2,
            release: release_rx2,
        });
        *stranded_fixture.installer.apply_error.lock().unwrap() = Some(ApplyError::Stranded {
            previous: PathBuf::from("/Applications/.tablebricks-update-42/TableBricks.app"),
            why: "no launcher".to_owned(),
        });
        stranded_fixture.publish(43);
        let before2 = stranded_fixture.updater.shared.finished.load(Ordering::SeqCst);
        stranded_fixture.updater.check_now();
        tokio::task::spawn_blocking(move || entered_rx2.recv().unwrap())
            .await
            .unwrap();

        assert!(!stranded_fixture.updater.install_on_quit());
        release_tx2.send(()).unwrap();
        let mut finished2 = false;
        for _ in 0..500 {
            if stranded_fixture.updater.shared.finished.load(Ordering::SeqCst) > before2 {
                finished2 = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(finished2, "case 2 worker never finished");
        {
            let state = stranded_fixture.updater.shared.lock();
            assert!(state.stranded);
            assert_eq!(state.staged.as_ref().map(|e| e.staged.build()), Some(42));
            assert_eq!(
                state.status,
                UpdateStatus::Installing {
                    version: "0.2.42".to_owned()
                }
            );
        }
        assert_eq!(stranded_fixture.logged("discard"), ["discard 43"]);

        // 3. Direct download_and_stage guard refuses to stage when Installing is active.
        let guard_fixture = Fixture::new(41, true).await;
        guard_fixture.publish(42);
        guard_fixture
            .updater
            .shared
            .set_status(UpdateStatus::Installing {
                version: "0.2.41".to_owned(),
            });
        let worker = Worker {
            shared: guard_fixture.updater.shared.clone(),
            config: guard_fixture.config.clone(),
            transport: Transport::new(guard_fixture.config.origins.clone(), "TableBricks/test").unwrap(),
            installer: guard_fixture.installer.clone(),
        };
        let mut zip = artifact_for(&guard_fixture.server, ZIP_PATH, &zip_body(42));
        zip.kind = KIND_APP_ZIP.to_owned();
        let release = Release {
            schema: SCHEMA,
            app: crate::BUNDLE_ID.to_owned(),
            channel: CHANNEL.to_owned(),
            version: "0.2.42".to_owned(),
            build: 42,
            published_at: "2026-11-26T12:00:00Z".to_owned(),
            expires_at: None,
            notes_url: None,
            highlights: Vec::new(),
            artifacts: vec![zip.clone()],
        };
        assert_eq!(worker.download_and_stage(&release, &zip).await, Ok(None));
        assert!(guard_fixture.logged("stage").is_empty());

        // 4. Failed install_on_quit during disposal of the prior bundle is not overwritten by stale Ready.
        let discard_fixture = Fixture::new(41, true).await;
        discard_fixture.publish(42);
        assert!(matches!(discard_fixture.check().await, UpdateStatus::Ready { .. }));

        let (entered_tx3, entered_rx3) = std_mpsc::channel();
        let (release_tx3, release_rx3) = std_mpsc::channel();
        *discard_fixture.installer.discard_gate.lock().unwrap() = Some(StageGate {
            entered: entered_tx3,
            release: release_rx3,
        });
        *discard_fixture.installer.apply_error.lock().unwrap() =
            Some(ApplyError::NotApplied(InstallError::Failed("swap failed".to_owned())));
        discard_fixture.publish(43);
        let before3 = discard_fixture.updater.shared.finished.load(Ordering::SeqCst);
        discard_fixture.updater.check_now();
        tokio::task::spawn_blocking(move || entered_rx3.recv().unwrap())
            .await
            .unwrap();

        assert!(!discard_fixture.updater.install_on_quit());
        assert_eq!(
            discard_fixture.updater.snapshot().status,
            UpdateStatus::Failed(UpdateFailure::Install)
        );
        release_tx3.send(()).unwrap();
        let mut finished3 = false;
        for _ in 0..500 {
            if discard_fixture.updater.shared.finished.load(Ordering::SeqCst) > before3 {
                finished3 = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(finished3, "case 4 worker never finished");
        assert_eq!(
            discard_fixture.updater.snapshot().status,
            UpdateStatus::Failed(UpdateFailure::Install)
        );
        assert!(discard_fixture.updater.shared.lock().staged.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_to_update_restores_ready_when_worker_channel_fails() {
        let make_updater = || {
            let host = Arc::new(FakeHost::default());
            let installer = Arc::new(FakeInstaller::new(true));
            let dir = tempfile::tempdir().unwrap();
            let release = Release {
                schema: SCHEMA,
                app: crate::BUNDLE_ID.to_owned(),
                channel: CHANNEL.to_owned(),
                version: "0.2.42".to_owned(),
                build: 42,
                published_at: "2026-11-26T12:00:00Z".to_owned(),
                expires_at: None,
                notes_url: Some("https://github.com/rselbach/TableBricks/releases/tag/v0.2.42".to_owned()),
                highlights: vec!["Greendale restart recovery".to_owned()],
                artifacts: Vec::new(),
            };
            let entry = StagedEntry {
                staged: Staged::detached(
                    PathBuf::from("/Applications/.tablebricks-update-42"),
                    PathBuf::from("/Applications/TableBricks.app"),
                    Expected::for_release(&release, OsVersion::parse("14.0").unwrap(), "anything"),
                ),
                notes_url: release.notes_url.clone(),
                highlights: release.highlights.clone(),
            };
            let ready = entry.ready_status();
            let shared = Arc::new(Shared {
                state: Mutex::new(State {
                    status: ready.clone(),
                    prefs: Prefs::fresh(true),
                    staged: Some(entry),
                    download_url: None,
                    notes_url: release.notes_url.clone(),
                    stranded: false,
                    failed_build: None,
                }),
                prefs_write: Mutex::new(()),
                prefs_file: dir.path().join("updater.json"),
                host: host.clone(),
                finished: AtomicUsize::new(0),
            });
            let (commands, receiver) = mpsc::unbounded_channel();
            let updater = Updater {
                shared,
                installer,
                commands,
            };
            (updater, receiver, host, ready, dir)
        };

        // 1. Command receiver dropped (commands.send fails).
        let (updater, receiver, host, ready, _dir) = make_updater();
        drop(receiver);
        assert!(!updater.restart_to_update());
        assert_eq!(updater.snapshot().status, ready);
        assert_eq!(host.changes.load(Ordering::SeqCst), 2);

        // 2. Worker receives Command::Restart and drops reply without sending (answer.recv fails).
        let (updater2, mut receiver2, host2, ready2, _dir2) = make_updater();
        let drop_task = tokio::spawn(async move {
            if let Some(Command::Restart(reply)) = receiver2.recv().await {
                drop(reply);
            }
        });
        let returned = tokio::task::spawn_blocking(move || (updater2.restart_to_update(), updater2))
            .await
            .unwrap();
        drop_task.await.unwrap();
        assert!(!returned.0);
        assert_eq!(returned.1.snapshot().status, ready2);
        assert_eq!(host2.changes.load(Ordering::SeqCst), 2);
    }
}
