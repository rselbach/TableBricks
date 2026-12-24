use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::DeflateDecoder;
use rustix::fs::{Access, CWD, FlockOperation, RenameFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::feed::{OsVersion, Release};

/// Staging folders next to the installed bundle start with this prefix.
pub const STAGING_PREFIX: &str = ".tablebricks-update-";

const RECEIPT: &str = "receipt.json";
const LOCK_TRIES: u32 = 10;
const RELAUNCH_WAIT_TENTHS: u32 = 600;

const WAITER: &str = r#"pid="$1"; shift; i=0
while /bin/kill -0 "$pid" 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -gt "$WAIT_TENTHS" ]; then
    printf 'relaunch timed out after %s tenths waiting for pid %s; previous bundle at %s\n' "$WAIT_TENTHS" "$pid" "${TB_BACKUP_PATH:-}" >&2
    exit 1
  fi
  /bin/sleep 0.1
done
"$@"
status=$?
if [ "$status" -ne 0 ]; then
  printf 'relaunch command failed with exit code %s; target=%s; previous bundle at %s\n' "$status" "${TB_TARGET_APP:-}" "${TB_BACKUP_PATH:-}" >&2
  exit "$status"
fi"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningBundle {
    pub path: PathBuf,
    pub version: String,
    pub build: u64,
    pub os_version: OsVersion,
}

pub fn detect_running_bundle() -> Option<RunningBundle> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let exe = fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    let macos = exe.parent()?;
    if macos.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let bundle = contents.parent()?;
    if bundle.extension().and_then(|e| e.to_str()) != Some("app") {
        return None;
    }
    let plist = contents.join("Info.plist");
    let bundle_id = plist_value(&plist, "CFBundleIdentifier").ok()?;
    if bundle_id != crate::BUNDLE_ID {
        return None;
    }
    let version = plist_value(&plist, "CFBundleShortVersionString").ok()?;
    if version.is_empty() {
        return None;
    }
    let build = plist_value(&plist, "CFBundleVersion")
        .ok()?
        .parse::<u64>()
        .ok()
        .filter(|&b| b > 0)?;
    let os_version = current_macos_version()?;
    Some(RunningBundle {
        path: bundle.to_path_buf(),
        version,
        build,
        os_version,
    })
}

fn current_macos_version() -> Option<OsVersion> {
    let output = Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    OsVersion::parse(raw.trim())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Rejected(String),
    Failed(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(why) | Self::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for InstallError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    NotApplied(InstallError),
    Stranded { previous: PathBuf, why: String },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotApplied(error) => error.fmt(f),
            Self::Stranded { previous, why } => write!(
                f,
                "{why}; the update is installed and the previous app is at {}",
                previous.display()
            ),
        }
    }
}

impl std::error::Error for ApplyError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub bundle_id: String,
    pub version: String,
    pub build: u64,
    pub os_version: OsVersion,
    pub requirement: String,
}

impl Expected {
    pub fn for_release(release: &Release, os_version: OsVersion, requirement: &str) -> Self {
        Self {
            bundle_id: crate::BUNDLE_ID.to_owned(),
            version: release.version.clone(),
            build: release.build,
            os_version,
            requirement: requirement.to_owned(),
        }
    }
}

/// Verified unpacked app bundle waiting in a sibling staging directory locked by receipt.
#[derive(Debug, Clone)]
pub struct Staged {
    pub folder: PathBuf,
    pub app: PathBuf,
    pub installed: PathBuf,
    pub expected: Expected,
    receipt: Option<Arc<fs::File>>,
}

impl Staged {
    pub fn build(&self) -> u64 {
        self.expected.build
    }

    pub fn version(&self) -> &str {
        &self.expected.version
    }

    #[cfg(test)]
    pub(crate) fn detached(folder: PathBuf, installed: PathBuf, expected: Expected) -> Self {
        Self {
            app: folder.join(crate::APP_NAME),
            folder,
            installed,
            expected,
            receipt: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    installed: PathBuf,
    build: u64,
}

/// Persisted record written when post-swap relaunch times out or exits non-zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaunchFailure {
    pub version: String,
    pub build: u64,
    pub installed: PathBuf,
    pub backup_path: PathBuf,
    pub log_path: PathBuf,
    pub reason: String,
}

fn bundle_tag(installed: &Path) -> String {
    let canonical = fs::canonicalize(installed).unwrap_or_else(|_| installed.to_path_buf());
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    digest[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn relaunch_marker_path(state_dir: &Path, installed: &Path) -> PathBuf {
    state_dir.join(format!("relaunch-pending-{}.json", bundle_tag(installed)))
}

fn relaunch_lock_path(state_dir: &Path, installed: &Path) -> PathBuf {
    state_dir.join(format!("relaunch-{}.lock", bundle_tag(installed)))
}

fn lock_relaunch_state(state_dir: &Path, installed: &Path) -> Result<fs::File, InstallError> {
    let lock_path = relaunch_lock_path(state_dir, installed);
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = options
        .open(&lock_path)
        .map_err(|error| failed("open", &lock_path, &error))?;
    rustix::fs::flock(&file, FlockOperation::LockExclusive)
        .map_err(|error| InstallError::Failed(format!("could not lock {}: {error}", lock_path.display())))?;
    Ok(file)
}

pub fn load_relaunch_failure(state_dir: &Path, installed: &Path) -> Option<RelaunchFailure> {
    let bytes = fs::read(relaunch_marker_path(state_dir, installed)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn clear_relaunch_failure(state_dir: &Path, installed: &Path) {
    drop(fs::remove_file(relaunch_marker_path(state_dir, installed)));
}

/// Reconciles any pending/failed relaunch marker and runs `cleanup` under the same per-bundle lock.
///
/// Returns `Some(failure)` without running `cleanup` if the marker belongs to a higher target build
/// (`running_build < failure.build`); otherwise clears confirmed diagnostics, runs `cleanup` while
/// holding the lock, and returns `None`.
pub fn reconcile_relaunch_on_startup(
    state_dir: &Path,
    installed: &Path,
    running_build: u64,
    cleanup: impl FnOnce(),
) -> Option<RelaunchFailure> {
    if fs::create_dir_all(state_dir).is_err() {
        return None;
    }
    let Ok(_lock) = lock_relaunch_state(state_dir, installed) else {
        return load_relaunch_failure(state_dir, installed)
            .filter(|failure| running_build < failure.build);
    };
    if let Some(failure) = load_relaunch_failure(state_dir, installed) {
        if running_build < failure.build {
            return Some(failure);
        }
        clear_relaunch_failure(state_dir, installed);
        let prefix = format!("relaunch-{}-", bundle_tag(installed));
        if let Ok(entries) = fs::read_dir(state_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(name_str) = name.to_str()
                    && let Some(rest) = name_str.strip_prefix(&prefix)
                    && name_str.ends_with(".log")
                    && let Some(log_build_str) = rest.split('-').next()
                    && let Ok(log_build) = log_build_str.parse::<u64>()
                    && log_build <= running_build
                {
                    drop(fs::remove_file(entry.path()));
                }
            }
        }
    }
    cleanup();
    None
}

fn write_relaunch_marker(marker_path: &Path, json: &[u8]) -> Result<(), InstallError> {
    let tmp = marker_path.with_extension(format!("json.tmp.{}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let write_res = options.open(&tmp).and_then(|mut file| {
        file.write_all(json)?;
        file.write_all(b"\n")?;
        file.sync_all()
    });
    if let Err(error) = write_res {
        drop(fs::remove_file(&tmp));
        return Err(failed("write", marker_path, &error));
    }
    fs::rename(&tmp, marker_path).map_err(|error| {
        drop(fs::remove_file(&tmp));
        failed("rename", marker_path, &error)
    })
}

/// Returns whether `bundle` sits in a writable non-translocated directory.
pub fn replaceable(bundle: &Path) -> bool {
    let translocated = bundle
        .components()
        .any(|component| component.as_os_str() == "AppTranslocation");
    let writable = |path: &Path| rustix::fs::access(path, Access::WRITE_OK).is_ok();
    !translocated
        && bundle.is_absolute()
        && bundle.parent().is_some_and(writable)
        && writable(bundle)
}

/// Unpacks `zip` into a sibling staging folder beside `installed` and verifies the bundle inside.
pub fn stage(zip: &Path, installed: &Path, expected: &Expected) -> Result<Staged, InstallError> {
    let installed = fs::canonicalize(installed).map_err(|error| failed("resolve", installed, &error))?;
    let parent = installed
        .parent()
        .ok_or_else(|| InstallError::Failed("the app has no parent folder".to_owned()))?;
    let (folder, receipt) = claim_folder(parent, &installed, expected.build)?;
    let unpack_dir = folder.join("unpack");
    let create_unpack = || -> std::io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&unpack_dir)
    };
    let staged = Staged {
        app: unpack_dir.join(crate::APP_NAME),
        folder,
        installed,
        expected: expected.clone(),
        receipt: Some(Arc::new(receipt)),
    };
    if let Err(error) = create_unpack() {
        discard(&staged);
        return Err(failed("create", &unpack_dir, &error));
    }
    let result = unpack(zip, &unpack_dir).and_then(|()| verify_bundle(&staged.app, expected));
    if let Err(error) = result {
        discard(&staged);
        return Err(error);
    }
    Ok(staged)
}

fn claim_folder(parent: &Path, installed: &Path, build: u64) -> Result<(PathBuf, fs::File), InstallError> {
    static ATTEMPT: AtomicU32 = AtomicU32::new(0);
    let receipt = serde_json::to_vec(&Receipt {
        installed: installed.to_path_buf(),
        build,
    })
    .map_err(|error| InstallError::Failed(format!("could not write the receipt: {error}")))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    for _ in 0..16 {
        let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let name = format!("{STAGING_PREFIX}{build}-{}-{nanos:x}-{attempt}", std::process::id());
        let folder = parent.join(name);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&folder) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(failed("create", &folder, &error)),
        }
        let path = folder.join(RECEIPT);
        let written = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| {
                rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive)?;
                file.write_all(&receipt)?;
                file.sync_all()?;
                Ok(file)
            });
        return match written {
            Ok(file) => Ok((folder, file)),
            Err(error) => {
                drop(remove_staging_folder(&folder));
                Err(failed("write", &path, &error))
            }
        };
    }
    Err(InstallError::Failed("could not create a staging folder".to_owned()))
}

fn owned_and_free(folder: &Path, installed: &Path) -> Option<fs::File> {
    let path = folder.join(RECEIPT);
    let is_file = fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file());
    if !is_file {
        return None;
    }
    let mut file = fs::File::open(&path).ok()?;
    if !try_lock(&file) {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let receipt: Receipt = serde_json::from_slice(&bytes).ok()?;
    (receipt.installed == installed).then_some(file)
}

fn try_lock(file: &fs::File) -> bool {
    for _ in 1..LOCK_TRIES {
        if rustix::fs::flock(file, FlockOperation::NonBlockingLockExclusive).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    rustix::fs::flock(file, FlockOperation::NonBlockingLockExclusive).is_ok()
}

pub fn discard(staged: &Staged) {
    if check_owned(staged).is_err() {
        return;
    }
    drop(remove_staging_folder(&staged.folder));
}

/// Removes unheld staging folders belonging to `installed`.
pub fn remove_leftovers(installed: &Path) {
    let Ok(installed) = fs::canonicalize(installed) else {
        return;
    };
    let Some(parent) = installed.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGING_PREFIX));
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !named || !is_dir {
            continue;
        }
        let folder = entry.path();
        let Some(_receipt) = owned_and_free(&folder, &installed) else {
            continue;
        };
        drop(remove_staging_folder(&folder));
    }
}

/// Atomically swaps `staged` with `installed` and optionally spawns a detached relauncher.
pub fn apply(
    staged: &Staged,
    running_build: u64,
    pid: u32,
    open_args: &[OsString],
    relaunch: bool,
) -> Result<(), ApplyError> {
    apply_with_diagnostics(staged, running_build, pid, open_args, relaunch, None)
}

/// Atomically swaps `staged` with `installed`, optionally recording relaunch diagnostics in `state_dir`.
pub fn apply_with_diagnostics(
    staged: &Staged,
    running_build: u64,
    pid: u32,
    open_args: &[OsString],
    relaunch: bool,
    state_dir: Option<&Path>,
) -> Result<(), ApplyError> {
    let mut command = vec![OsString::from("/usr/bin/open")];
    command.extend(open_args.iter().cloned());
    command.push(staged.installed.clone().into_os_string());
    apply_with(staged, running_build, &swap, || {
        if !relaunch {
            return Ok(());
        }
        let diag = state_dir.map(|dir| RelaunchDiag {
            version: staged.version(),
            target_build: staged.build(),
            installed: &staged.installed,
            backup_path: &staged.app,
            state_dir: dir,
        });
        run_after_exit_with_wait(pid, &command, RELAUNCH_WAIT_TENTHS, diag)
    })
}

fn apply_with(
    staged: &Staged,
    running_build: u64,
    swap_fn: &dyn Fn(&Path, &Path) -> Result<(), InstallError>,
    relaunch: impl FnOnce() -> Result<(), InstallError>,
) -> Result<(), ApplyError> {
    let _installed = lock_installed(&staged.installed, running_build).map_err(ApplyError::NotApplied)?;
    check_owned(staged).map_err(ApplyError::NotApplied)?;
    verify_bundle(&staged.app, &staged.expected).map_err(ApplyError::NotApplied)?;
    swap_fn(&staged.app, &staged.installed).map_err(ApplyError::NotApplied)?;
    let Err(error) = relaunch() else {
        return Ok(());
    };
    match swap_fn(&staged.app, &staged.installed) {
        Ok(()) => Err(ApplyError::NotApplied(error)),
        Err(undo) => Err(ApplyError::Stranded {
            previous: staged.app.clone(),
            why: format!("{error}, and undoing the swap failed: {undo}"),
        }),
    }
}

fn lock_installed(installed: &Path, running_build: u64) -> Result<fs::File, InstallError> {
    let bundle = fs::File::open(installed).map_err(|error| failed("open", installed, &error))?;
    if !try_lock(&bundle) {
        return Err(InstallError::Failed(
            "another TableBricks instance is updating this copy".to_owned(),
        ));
    }
    let locked = bundle.metadata().map_err(|error| failed("inspect", installed, &error))?;
    let current = fs::symlink_metadata(installed).map_err(|error| failed("inspect", installed, &error))?;
    let build = plist_value(&installed.join("Contents/Info.plist"), "CFBundleVersion");
    let same = (locked.dev(), locked.ino()) == (current.dev(), current.ino())
        && build.as_deref() == Ok(running_build.to_string().as_str());
    if !same {
        return Err(InstallError::Failed(format!(
            "{} is no longer build {running_build}",
            installed.display()
        )));
    }
    Ok(bundle)
}

fn check_owned(staged: &Staged) -> Result<(), InstallError> {
    let refused = |why: &str| {
        Err(InstallError::Rejected(format!(
            "the staged update at {} {why}",
            staged.folder.display()
        )))
    };
    let Some(receipt) = &staged.receipt else {
        return refused("has no receipt");
    };
    let held = receipt
        .metadata()
        .map_err(|error| failed("inspect", &staged.folder, &error))?;
    let Ok(on_disk) = fs::symlink_metadata(staged.folder.join(RECEIPT)) else {
        return refused("lost its receipt");
    };
    if (held.dev(), held.ino()) != (on_disk.dev(), on_disk.ino()) {
        return refused("has a replaced receipt");
    }
    let mut bytes = Vec::new();
    fs::File::open(staged.folder.join(RECEIPT))
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .map_err(|error| failed("read", &staged.folder, &error))?;
    let want = Receipt {
        installed: staged.installed.clone(),
        build: staged.expected.build,
    };
    match serde_json::from_slice::<Receipt>(&bytes) {
        Ok(receipt) if receipt == want => Ok(()),
        _ => refused("belongs to another install"),
    }
}

struct RelaunchDiag<'a> {
    version: &'a str,
    target_build: u64,
    installed: &'a Path,
    backup_path: &'a Path,
    state_dir: &'a Path,
}

fn create_relaunch_log(
    state_dir: &Path,
    installed: &Path,
    target_build: u64,
) -> Result<(PathBuf, fs::File), InstallError> {
    static ATTEMPT: AtomicU32 = AtomicU32::new(0);
    let tag = bundle_tag(installed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let pid = std::process::id();
    for _ in 0..16 {
        let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let log_path = state_dir.join(format!("relaunch-{tag}-{target_build}-{pid}-{nanos:x}-{attempt}.log"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        match options.open(&log_path) {
            Ok(file) => return Ok((log_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(failed("open", &log_path, &error)),
        }
    }
    Err(InstallError::Failed("could not create a relaunch log file".to_owned()))
}

/// Launches a detached `/bin/sh` process waiting for `pid` to exit before executing `command`.
pub fn run_after_exit(pid: u32, command: &[OsString]) -> Result<(), InstallError> {
    run_after_exit_with_wait(pid, command, RELAUNCH_WAIT_TENTHS, None)
}

fn run_after_exit_with_wait(
    pid: u32,
    command: &[OsString],
    wait_tenths: u32,
    diag: Option<RelaunchDiag<'_>>,
) -> Result<(), InstallError> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(WAITER)
        .arg("tablebricks-relaunch")
        .arg(pid.to_string())
        .args(command)
        .env("WAIT_TENTHS", wait_tenths.to_string())
        .stdin(Stdio::null())
        .process_group(0);

    let mut _diag_lock = None;
    let mut pending_target: Option<(&Path, PathBuf)> = None;
    if let Some(diag) = diag {
        fs::create_dir_all(diag.state_dir).map_err(|error| failed("create", diag.state_dir, &error))?;
        let canonical_installed =
            fs::canonicalize(diag.installed).unwrap_or_else(|_| diag.installed.to_path_buf());
        _diag_lock = Some(lock_relaunch_state(diag.state_dir, &canonical_installed)?);
        let (log_path, log_file) =
            create_relaunch_log(diag.state_dir, &canonical_installed, diag.target_build)?;
        let marker_path = relaunch_marker_path(diag.state_dir, &canonical_installed);

        let stderr_file = log_file.try_clone().map_err(|error| failed("clone", &log_path, &error))?;
        let pending_record = serde_json::to_vec(&RelaunchFailure {
            version: diag.version.to_owned(),
            build: diag.target_build,
            installed: canonical_installed.clone(),
            backup_path: diag.backup_path.to_path_buf(),
            log_path: log_path.clone(),
            reason: format!(
                "relaunch did not confirm startup for build {} ({})",
                diag.target_build, diag.version
            ),
        })
        .map_err(|error| InstallError::Failed(format!("could not encode pending record: {error}")))?;
        write_relaunch_marker(&marker_path, &pending_record)?;

        cmd.stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file))
            .env("TB_BACKUP_PATH", diag.backup_path)
            .env("TB_TARGET_APP", &canonical_installed);
        pending_target = Some((diag.state_dir, canonical_installed));
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }

    cmd.spawn().map(drop).map_err(|error| {
        if let Some((dir, installed)) = pending_target {
            clear_relaunch_failure(dir, &installed);
        }
        InstallError::Failed(format!("could not start the relauncher: {error}"))
    })
}

fn swap(a: &Path, b: &Path) -> Result<(), InstallError> {
    rustix::fs::renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).map_err(|error| {
        InstallError::Failed(format!("could not swap {} and {}: {error}", a.display(), b.display()))
    })
}

fn unpack(zip: &Path, folder: &Path) -> Result<(), InstallError> {
    validate_zip(zip)?;
    let output = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip)
        .arg(folder)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| InstallError::Failed(format!("could not run ditto: {error}")))?;
    if !output.status.success() {
        return Err(InstallError::Rejected(format!(
            "could not unpack the update: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

const MAX_UNCOMPRESSED_ZIP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ZIP_ENTRIES: u64 = 100_000;
const MAX_SYMLINK_HOPS: usize = 32;

fn validate_zip(zip: &Path) -> Result<(), InstallError> {
    use std::io::{Seek, SeekFrom};

    let reject = |why: &str| InstallError::Rejected(format!("invalid update archive: {why}"));
    let mut file = fs::File::open(zip).map_err(|e| failed("open", zip, &e))?;
    let file_len = file.metadata().map_err(|e| failed("read", zip, &e))?.len();
    if file_len < 22 {
        return Err(reject("truncated ZIP archive"));
    }

    let tail_len = file_len.min(65_577) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start)).map_err(|e| failed("seek", zip, &e))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).map_err(|e| failed("read", zip, &e))?;

    let eocd_pos = (0..=tail_len - 22)
        .rev()
        .find(|&i| {
            tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06]
                && usize::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]])) == tail_len - i - 22
        })
        .ok_or_else(|| reject("missing ZIP end-of-central-directory"))?;
    let eocd = &tail[eocd_pos..];
    let eocd_abs = tail_start + eocd_pos as u64;
    let disk_number = u16::from_le_bytes([eocd[4], eocd[5]]);
    let cd_disk = u16::from_le_bytes([eocd[6], eocd[7]]);
    let entries_on_disk = u16::from_le_bytes([eocd[8], eocd[9]]);
    let entries_total = u16::from_le_bytes([eocd[10], eocd[11]]);
    let cd_size_32 = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]);
    let cd_offset_32 = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]);
    let mut entries = u64::from(entries_total);
    let mut cd_size = u64::from(cd_size_32);
    let mut cd_offset = u64::from(cd_offset_32);
    let cd_end_limit;

    let has_z64_locator = eocd_pos >= 20 && tail[eocd_pos - 20..eocd_pos - 16] == [0x50, 0x4b, 0x06, 0x07];
    let is_zip64 = has_z64_locator
        || disk_number == 0xFFFF
        || cd_disk == 0xFFFF
        || entries_on_disk == 0xFFFF
        || entries_total == 0xFFFF
        || cd_size_32 == 0xFFFF_FFFF
        || cd_offset_32 == 0xFFFF_FFFF;

    if is_zip64 {
        if (disk_number != 0 && disk_number != 0xFFFF) || (cd_disk != 0 && cd_disk != 0xFFFF) {
            return Err(reject("multi-disk ZIP archive"));
        }
        if !has_z64_locator {
            return Err(reject("missing ZIP64 locator"));
        }
        let loc = &tail[eocd_pos - 20..eocd_pos];
        let loc_cd_disk = u32::from_le_bytes([loc[4], loc[5], loc[6], loc[7]]);
        let z64_offset = u64::from_le_bytes(loc[8..16].try_into().unwrap_or([0; 8]));
        let loc_total_disks = u32::from_le_bytes([loc[16], loc[17], loc[18], loc[19]]);
        if loc_cd_disk != 0 || loc_total_disks != 1 {
            return Err(reject("multi-disk ZIP archive"));
        }
        let loc_abs = tail_start + (eocd_pos - 20) as u64;
        if z64_offset.checked_add(56).is_none_or(|end| end > loc_abs) {
            return Err(reject("invalid ZIP64 end-of-central-directory"));
        }
        file.seek(SeekFrom::Start(z64_offset)).map_err(|e| failed("seek", zip, &e))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64).map_err(|e| failed("read", zip, &e))?;
        if z64[0..4] != [0x50, 0x4b, 0x06, 0x06] {
            return Err(reject("invalid ZIP64 end-of-central-directory"));
        }
        let z64_rec_size = u64::from_le_bytes(z64[4..12].try_into().unwrap_or([0; 8]));
        if z64_rec_size < 44
            || z64_offset
                .checked_add(12)
                .and_then(|n| n.checked_add(z64_rec_size))
                .is_none_or(|end| end > loc_abs)
        {
            return Err(reject("invalid ZIP64 end-of-central-directory"));
        }
        let z64_disk = u32::from_le_bytes([z64[16], z64[17], z64[18], z64[19]]);
        let z64_cd_disk = u32::from_le_bytes([z64[20], z64[21], z64[22], z64[23]]);
        if z64_disk != 0 || z64_cd_disk != 0 {
            return Err(reject("multi-disk ZIP archive"));
        }
        let z64_entries_on_disk = u64::from_le_bytes(z64[24..32].try_into().unwrap_or([0; 8]));
        let z64_entries = u64::from_le_bytes(z64[32..40].try_into().unwrap_or([0; 8]));
        if z64_entries_on_disk != z64_entries {
            return Err(reject("central directory entry count mismatch"));
        }
        let z64_cd_size = u64::from_le_bytes(z64[40..48].try_into().unwrap_or([0; 8]));
        let z64_cd_offset = u64::from_le_bytes(z64[48..56].try_into().unwrap_or([0; 8]));
        if (entries_on_disk != 0xFFFF && u64::from(entries_on_disk) != z64_entries_on_disk)
            || (entries_total != 0xFFFF && u64::from(entries_total) != z64_entries)
            || (cd_size_32 != 0xFFFF_FFFF && u64::from(cd_size_32) != z64_cd_size)
            || (cd_offset_32 != 0xFFFF_FFFF && u64::from(cd_offset_32) != z64_cd_offset)
        {
            return Err(reject("ZIP64 end-of-central-directory mismatch"));
        }
        entries = z64_entries;
        cd_size = z64_cd_size;
        cd_offset = z64_cd_offset;
        cd_end_limit = z64_offset;
    } else {
        if disk_number != 0 || cd_disk != 0 {
            return Err(reject("multi-disk ZIP archive"));
        }
        if entries_on_disk != entries_total {
            return Err(reject("central directory entry count mismatch"));
        }
        cd_end_limit = eocd_abs;
    }

    if entries > MAX_ZIP_ENTRIES {
        return Err(reject("too many archive entries"));
    }
    if cd_size > MAX_CENTRAL_DIR_BYTES {
        return Err(reject("central directory too large"));
    }
    if cd_offset.checked_add(cd_size).is_none_or(|end| end > cd_end_limit) {
        return Err(reject("central directory exceeds archive size"));
    }
    let cd_len = usize::try_from(cd_size).map_err(|_| reject("central directory too large"))?;
    file.seek(SeekFrom::Start(cd_offset)).map_err(|e| failed("seek", zip, &e))?;
    let mut cd = vec![0u8; cd_len];
    file.read_exact(&mut cd).map_err(|e| failed("read", zip, &e))?;

    let mut pos = 0usize;
    let mut actual_uncompressed = 0u64;
    let mut seen_paths = HashSet::new();
    let mut entry_paths = Vec::new();
    let mut symlinks = HashMap::new();
    let mut inflate_buf = [0u8; 16 * 1024];

    for _ in 0..entries {
        if pos + 46 > cd.len() || cd[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(reject("malformed central directory header"));
        }
        let flags = u16::from_le_bytes([cd[pos + 8], cd[pos + 9]]);
        if flags & 0x0001 != 0 {
            return Err(reject("encrypted entry"));
        }
        let method = u16::from_le_bytes([cd[pos + 10], cd[pos + 11]]);
        if method != 0 && method != 8 {
            return Err(reject("unsupported compression method"));
        }
        let crc32 = u32::from_le_bytes([cd[pos + 16], cd[pos + 17], cd[pos + 18], cd[pos + 19]]);
        let mut comp_size = u64::from(u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]));
        let mut uncomp_size = u64::from(u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]));
        let name_len = usize::from(u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]));
        let extra_len = usize::from(u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]));
        let comment_len = usize::from(u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]));
        let disk_start_16 = u16::from_le_bytes([cd[pos + 34], cd[pos + 35]]);
        let mut disk_start = u32::from(disk_start_16);
        let ext_attrs = u32::from_le_bytes([cd[pos + 38], cd[pos + 39], cd[pos + 40], cd[pos + 41]]);
        let mut local_offset = u64::from(u32::from_le_bytes([cd[pos + 42], cd[pos + 43], cd[pos + 44], cd[pos + 45]]));

        let name_start = pos + 46;
        let extra_start = name_start + name_len;
        let next_pos = extra_start + extra_len + comment_len;
        if next_pos > cd.len() {
            return Err(reject("truncated central directory entry"));
        }
        let name = std::str::from_utf8(&cd[name_start..extra_start])
            .map_err(|_| reject("non-UTF-8 entry name"))?;

        let need_uncomp = uncomp_size == 0xFFFF_FFFF;
        let need_comp = comp_size == 0xFFFF_FFFF;
        let need_offset = local_offset == 0xFFFF_FFFF;
        let need_disk = disk_start_16 == 0xFFFF;
        if need_uncomp || need_comp || need_offset || need_disk {
            let extra = &cd[extra_start..extra_start + extra_len];
            let mut ep = 0;
            let mut found = false;
            while ep + 4 <= extra.len() {
                let id = u16::from_le_bytes([extra[ep], extra[ep + 1]]);
                let sz = usize::from(u16::from_le_bytes([extra[ep + 2], extra[ep + 3]]));
                ep += 4;
                if ep + sz > extra.len() {
                    return Err(reject("missing ZIP64 extra field"));
                }
                if id == 0x0001 {
                    let mut p = ep;
                    if need_uncomp {
                        if p + 8 > ep + sz {
                            return Err(reject("missing ZIP64 extra field"));
                        }
                        uncomp_size = u64::from_le_bytes(extra[p..p + 8].try_into().unwrap_or([0; 8]));
                        p += 8;
                    }
                    if need_comp {
                        if p + 8 > ep + sz {
                            return Err(reject("missing ZIP64 extra field"));
                        }
                        comp_size = u64::from_le_bytes(extra[p..p + 8].try_into().unwrap_or([0; 8]));
                        p += 8;
                    }
                    if need_offset {
                        if p + 8 > ep + sz {
                            return Err(reject("missing ZIP64 extra field"));
                        }
                        local_offset = u64::from_le_bytes(extra[p..p + 8].try_into().unwrap_or([0; 8]));
                        p += 8;
                    }
                    if need_disk {
                        if p + 4 > ep + sz {
                            return Err(reject("missing ZIP64 extra field"));
                        }
                        disk_start = u32::from_le_bytes(extra[p..p + 4].try_into().unwrap_or([0; 4]));
                    }
                    found = true;
                    break;
                }
                ep += sz;
            }
            if !found {
                return Err(reject("missing ZIP64 extra field"));
            }
        }
        if disk_start != 0 {
            return Err(reject("multi-disk ZIP archive"));
        }

        validate_zip_entry_path(name).map_err(reject)?;
        let norm = name.trim_end_matches('/');
        let norm_lower = norm.to_ascii_lowercase();
        if !seen_paths.insert(norm_lower.clone()) {
            return Err(reject("duplicate entry path"));
        }
        entry_paths.push(norm.to_owned());

        let expected_hdr = ZipEntryHeader {
            cd_offset,
            local_offset,
            name,
            flags,
            method,
            crc32,
            comp_size,
            uncomp_size,
        };
        let data_offset = local_data_offset(&mut file, &expected_hdr).map_err(reject)?;

        let unix_mode = (ext_attrs >> 16) & 0o170000;
        if unix_mode == 0o120000 {
            if norm == crate::APP_NAME {
                return Err(reject("root bundle cannot be a symlink"));
            }
            if method != 0 || (flags & 0x0008) != 0 || uncomp_size > 4096 || comp_size != uncomp_size {
                return Err(reject("unsupported symlink entry"));
            }
            let target_len = usize::try_from(comp_size).map_err(|_| reject("unsupported symlink entry"))?;
            file.seek(SeekFrom::Start(data_offset)).map_err(|_| reject("unreadable symlink entry"))?;
            let mut target = vec![0u8; target_len];
            file.read_exact(&mut target).map_err(|_| reject("unreadable symlink entry"))?;
            let target_str = std::str::from_utf8(&target).map_err(|_| reject("non-UTF-8 symlink target"))?;
            if !target_str.is_ascii() {
                return Err(reject("non-ASCII symlink target"));
            }
            if target_str.is_empty() || target_str.starts_with('/') || target_str.contains('\0') {
                return Err(reject("symlink escapes TableBricks.app/"));
            }
            actual_uncompressed = actual_uncompressed
                .checked_add(uncomp_size)
                .filter(|&total| total <= MAX_UNCOMPRESSED_ZIP_BYTES)
                .ok_or_else(|| reject("uncompressed size exceeds limit"))?;
            symlinks.insert(norm_lower, (norm.to_owned(), target_str.to_owned()));
        } else if method == 0 {
            if comp_size != uncomp_size {
                return Err(reject("stored entry size mismatch"));
            }
            actual_uncompressed = actual_uncompressed
                .checked_add(uncomp_size)
                .filter(|&total| total <= MAX_UNCOMPRESSED_ZIP_BYTES)
                .ok_or_else(|| reject("uncompressed size exceeds limit"))?;
        } else {
            file.seek(SeekFrom::Start(data_offset)).map_err(|_| reject("unreadable archive entry"))?;
            let mut decoder = DeflateDecoder::new((&mut file).take(comp_size));
            let mut entry_actual = 0u64;
            loop {
                let n = decoder
                    .read(&mut inflate_buf)
                    .map_err(|_| reject("corrupt deflate stream"))?;
                if n == 0 {
                    break;
                }
                entry_actual = entry_actual
                    .checked_add(n as u64)
                    .filter(|&total| total <= uncomp_size)
                    .ok_or_else(|| reject("deflated entry exceeds declared size"))?;
                actual_uncompressed = actual_uncompressed
                    .checked_add(n as u64)
                    .filter(|&total| total <= MAX_UNCOMPRESSED_ZIP_BYTES)
                    .ok_or_else(|| reject("uncompressed size exceeds limit"))?;
            }
            if entry_actual != uncomp_size {
                return Err(reject("deflated entry size mismatch"));
            }
        }

        pos = next_pos;
    }

    if pos != cd.len() {
        return Err(reject("trailing data in central directory"));
    }

    validate_zip_symlinks(&entry_paths, &symlinks).map_err(reject)?;
    Ok(())
}

struct ZipEntryHeader<'a> {
    cd_offset: u64,
    local_offset: u64,
    name: &'a str,
    flags: u16,
    method: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
}

fn validate_zip_entry_path(name: &str) -> Result<(), &'static str> {
    if !name.is_ascii() {
        return Err("non-ASCII entry path");
    }
    if name.is_empty() || name.starts_with('/') || name.contains('\\') || name.contains('\0') {
        return Err("unsafe entry path");
    }
    let trimmed = name.trim_end_matches('/');
    if trimmed != crate::APP_NAME && !trimmed.starts_with("TableBricks.app/") {
        return Err("entry outside TableBricks.app/");
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("traversal segment in entry path");
        }
    }
    Ok(())
}

fn local_data_offset(file: &mut fs::File, expected: &ZipEntryHeader<'_>) -> Result<u64, &'static str> {
    use std::io::{Seek, SeekFrom};

    if expected.local_offset.checked_add(30).is_none_or(|end| end > expected.cd_offset) {
        return Err("local header offset out of bounds");
    }
    file.seek(SeekFrom::Start(expected.local_offset))
        .map_err(|_| "unreadable local header")?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header).map_err(|_| "unreadable local header")?;
    if header[0..4] != [0x50, 0x4b, 0x03, 0x04] {
        return Err("bad local header");
    }
    let local_flags = u16::from_le_bytes([header[6], header[7]]);
    if local_flags & 0x0001 != 0 {
        return Err("encrypted entry");
    }
    if local_flags != expected.flags {
        return Err("local header flags mismatch");
    }
    let local_method = u16::from_le_bytes([header[8], header[9]]);
    if local_method != expected.method {
        return Err("local header compression method mismatch");
    }
    let local_crc32 = u32::from_le_bytes([header[14], header[15], header[16], header[17]]);
    let local_comp_32 = u32::from_le_bytes([header[18], header[19], header[20], header[21]]);
    let local_uncomp_32 = u32::from_le_bytes([header[22], header[23], header[24], header[25]]);
    let name_len = usize::from(u16::from_le_bytes([header[26], header[27]]));
    let extra_len = usize::from(u16::from_le_bytes([header[28], header[29]]));
    if name_len != expected.name.len() {
        return Err("local header name mismatch");
    }
    let data_offset = expected
        .local_offset
        .checked_add(30)
        .and_then(|n| n.checked_add(name_len as u64))
        .and_then(|n| n.checked_add(extra_len as u64))
        .ok_or("local header offset overflow")?;
    if data_offset.checked_add(expected.comp_size).is_none_or(|end| end > expected.cd_offset) {
        return Err("entry data exceeds archive size");
    }

    let mut local_name = vec![0u8; name_len];
    file.read_exact(&mut local_name).map_err(|_| "unreadable local header")?;
    if local_name != expected.name.as_bytes() {
        return Err("local header name mismatch");
    }

    let mut local_comp = u64::from(local_comp_32);
    let mut local_uncomp = u64::from(local_uncomp_32);
    if local_comp_32 == 0xFFFF_FFFF || local_uncomp_32 == 0xFFFF_FFFF {
        let mut local_extra = vec![0u8; extra_len];
        file.read_exact(&mut local_extra).map_err(|_| "unreadable local header")?;
        let mut ep = 0usize;
        let mut found = false;
        while ep + 4 <= local_extra.len() {
            let id = u16::from_le_bytes([local_extra[ep], local_extra[ep + 1]]);
            let sz = usize::from(u16::from_le_bytes([local_extra[ep + 2], local_extra[ep + 3]]));
            ep += 4;
            if ep + sz > local_extra.len() {
                return Err("missing local ZIP64 extra field");
            }
            if id == 0x0001 {
                if sz < 16 {
                    return Err("missing local ZIP64 extra field");
                }
                let z64_uncomp = u64::from_le_bytes(local_extra[ep..ep + 8].try_into().unwrap_or([0; 8]));
                let z64_comp = u64::from_le_bytes(local_extra[ep + 8..ep + 16].try_into().unwrap_or([0; 8]));
                if (local_uncomp_32 != 0xFFFF_FFFF && u64::from(local_uncomp_32) != z64_uncomp)
                    || (local_comp_32 != 0xFFFF_FFFF && u64::from(local_comp_32) != z64_comp)
                {
                    return Err("local header size mismatch");
                }
                local_uncomp = z64_uncomp;
                local_comp = z64_comp;
                found = true;
                break;
            }
            ep += sz;
        }
        if !found {
            return Err("missing local ZIP64 extra field");
        }
    }

    let sizes_and_crc_match = local_crc32 == expected.crc32
        && local_comp == expected.comp_size
        && local_uncomp == expected.uncomp_size;
    if (local_flags & 0x0008) == 0 {
        if local_crc32 != expected.crc32 {
            return Err("local header CRC-32 mismatch");
        }
        if local_comp != expected.comp_size || local_uncomp != expected.uncomp_size {
            return Err("local header size mismatch");
        }
    } else if !(local_crc32 == 0 && local_comp_32 == 0 && local_uncomp_32 == 0) && !sizes_and_crc_match {
        return Err("local header size mismatch");
    }

    Ok(data_offset)
}

fn validate_zip_symlinks(
    entry_paths: &[String],
    symlinks: &HashMap<String, (String, String)>,
) -> Result<(), &'static str> {
    if symlinks.is_empty() {
        return Ok(());
    }
    for entry in entry_paths {
        for (idx, b) in entry.bytes().enumerate() {
            if b == b'/' && symlinks.contains_key(&entry[..idx].to_ascii_lowercase()) {
                return Err("entry traverses symlink");
            }
        }
    }
    for (entry_norm, target) in symlinks.values() {
        let mut resolved: Vec<String> = entry_norm
            .split('/')
            .map(str::to_owned)
            .collect();
        resolved.pop();
        let mut queue: VecDeque<String> = target.split('/').map(str::to_owned).collect();
        let mut hops = 0usize;
        while let Some(seg) = queue.pop_front() {
            match seg.as_str() {
                "" | "." => {}
                ".." => {
                    if resolved.len() <= 1 {
                        return Err("symlink escapes TableBricks.app/");
                    }
                    resolved.pop();
                }
                _ => {
                    resolved.push(seg);
                    let candidate = resolved.join("/").to_ascii_lowercase();
                    if let Some((_, next_target)) = symlinks.get(&candidate) {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err("symlink chain too deep");
                        }
                        resolved.pop();
                        for part in next_target.split('/').rev() {
                            queue.push_front(part.to_owned());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn verify_bundle(app: &Path, expected: &Expected) -> Result<(), InstallError> {
    let rejected = |why: String| Err(InstallError::Rejected(why));
    let is_dir = fs::symlink_metadata(app).is_ok_and(|meta| meta.file_type().is_dir());
    if !is_dir {
        return rejected("the update has no TableBricks.app folder".to_owned());
    }
    let plist = app.join("Contents/Info.plist");
    let value = |key: &str| plist_value(&plist, key);
    let bundle_id = value("CFBundleIdentifier")?;
    if bundle_id != expected.bundle_id {
        return rejected(format!("the update is {bundle_id}, not {}", expected.bundle_id));
    }
    let version = value("CFBundleShortVersionString")?;
    if version != expected.version {
        return rejected(format!("the update is version {version}, not {}", expected.version));
    }
    let build = value("CFBundleVersion")?;
    if build != expected.build.to_string() {
        return rejected(format!("the update is build {build}, not {}", expected.build));
    }
    let minimum = value("LSMinimumSystemVersion")?;
    match OsVersion::parse(&minimum) {
        Some(minimum) if minimum <= expected.os_version => {}
        _ => return rejected(format!("the update needs macOS {minimum}")),
    }
    let executable = value("CFBundleExecutable")?;
    if executable.contains('/') || executable.starts_with('.') {
        return rejected(format!("the update's executable is {executable:?}"));
    }
    let header = read_head(&app.join("Contents/MacOS").join(&executable))?;
    if !has_arm64(&header) {
        return rejected("the update has no arm64 executable".to_owned());
    }
    let output = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(format!("-R={}", expected.requirement.trim()))
        .arg(app)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| InstallError::Failed(format!("could not run codesign: {error}")))?;
    if !output.status.success() {
        return rejected(format!(
            "the update's code signature is not TableBricks's notarized Developer ID: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn plist_value(plist: &Path, key: &str) -> Result<String, InstallError> {
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(plist)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| InstallError::Failed(format!("could not run plutil: {error}")))?;
    if !output.status.success() {
        return Err(InstallError::Rejected(format!("the update's Info.plist has no {key}")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn read_head(path: &Path) -> Result<Vec<u8>, InstallError> {
    let mut head = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(4096).read_to_end(&mut head))
        .map_err(|_| InstallError::Rejected("the update's executable is unreadable".to_owned()))?;
    Ok(head)
}

const CPU_TYPE_ARM64: u32 = 0x0100_000c;

fn has_arm64(head: &[u8]) -> bool {
    let word = |at: usize, big: bool| -> Option<u32> {
        let bytes: [u8; 4] = head.get(at..at + 4)?.try_into().ok()?;
        Some(match big {
            true => u32::from_be_bytes(bytes),
            false => u32::from_le_bytes(bytes),
        })
    };
    match word(0, true) {
        Some(0xcffa_edfe) => word(4, false) == Some(CPU_TYPE_ARM64),
        Some(magic @ (0xcafe_babe | 0xcafe_babf)) => {
            let stride = if magic == 0xcafe_babe { 20 } else { 32 };
            let count = word(4, true).unwrap_or(0).min(16) as usize;
            (0..count).any(|index| word(8 + index * stride, true) == Some(CPU_TYPE_ARM64))
        }
        _ => false,
    }
}

fn remove_staging_folder(folder: &Path) -> Result<(), InstallError> {
    let named = folder
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(STAGING_PREFIX));
    if !named {
        return Err(InstallError::Failed(format!("refused to remove {}", folder.display())));
    }
    match fs::symlink_metadata(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed("inspect", folder, &error)),
        Ok(meta) if meta.file_type().is_dir() => {
            make_writable(folder);
            fs::remove_dir_all(folder).map_err(|error| failed("remove", folder, &error))
        }
        Ok(_) => fs::remove_file(folder).map_err(|error| failed("remove", folder, &error)),
    }
}

fn make_writable(folder: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::symlink_metadata(folder) {
        let mut permissions = meta.permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        drop(fs::set_permissions(folder, permissions));
    }
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

fn failed(action: &str, path: &Path, error: &std::io::Error) -> InstallError {
    InstallError::Failed(format!("could not {action} {}: {error}", path.display()))
}

#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use std::time::Instant;

    use super::*;

    const TEST_ID: &str = "com.rselbach.tablebricks";
    const TEST_REQUIREMENT: &str = "identifier \"com.rselbach.tablebricks\"";

    pub(crate) fn bundle(root: &Path, id: &str, version: &str, build: u64) -> PathBuf {
        let app = root.join(crate::APP_NAME);
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::copy("/usr/bin/true", app.join("Contents/MacOS/TableBricks")).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>{id}</string>\
                 <key>CFBundleExecutable</key><string>TableBricks</string>\
                 <key>CFBundleShortVersionString</key><string>{version}</string>\
                 <key>CFBundleVersion</key><string>{build}</string>\
                 <key>LSMinimumSystemVersion</key><string>14.0</string>\
                 </dict></plist>"
            ),
        )
        .unwrap();
        let status = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", id])
            .arg(&app)
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        app
    }

    pub(crate) fn zip(app: &Path, out: &Path) {
        let status = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(app)
            .arg(out)
            .status()
            .unwrap();
        assert!(status.success());
    }

    pub(crate) fn expected(version: &str, build: u64) -> Expected {
        Expected {
            bundle_id: TEST_ID.to_owned(),
            version: version.to_owned(),
            build,
            os_version: OsVersion::parse("14.0").unwrap(),
            requirement: TEST_REQUIREMENT.to_owned(),
        }
    }

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn the_developer_id_requirement_compiles() {
        let status = Command::new("/usr/bin/csreq")
            .arg(format!("-r={}", crate::CODE_REQUIREMENT.trim()))
            .arg("-t")
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn only_the_promised_app_passes() {
        let root = scratch();
        let app = bundle(&root.path().join("good"), TEST_ID, "0.2.0", 42);
        verify_bundle(&app, &expected("0.2.0", 42)).unwrap();

        let cases = [
            ("another version", expected("0.2.1", 42)),
            ("another build", expected("0.2.0", 43)),
            (
                "too old an OS",
                Expected {
                    os_version: OsVersion::parse("13.5").unwrap(),
                    ..expected("0.2.0", 42)
                },
            ),
            (
                "an ad hoc signature is not Developer ID",
                Expected {
                    requirement: crate::CODE_REQUIREMENT.to_owned(),
                    ..expected("0.2.0", 42)
                },
            ),
        ];
        for (name, tc) in cases {
            let got = verify_bundle(&app, &tc);
            assert!(matches!(got, Err(InstallError::Rejected(_))), "{name}: {got:?}");
        }

        let other = bundle(&root.path().join("other"), "edu.greendale.tablebricks", "0.2.0", 42);
        assert!(verify_bundle(&other, &expected("0.2.0", 42)).is_err());

        fs::write(app.join("Contents/MacOS/TableBricks"), b"Senor Chang was here").unwrap();
        assert!(verify_bundle(&app, &expected("0.2.0", 42)).is_err());
    }

    #[test]
    fn mach_o_headers_name_their_architectures() {
        let thin = |cpu: u32| {
            let mut head = 0xfeed_facf_u32.to_le_bytes().to_vec();
            head.extend(cpu.to_le_bytes());
            head
        };
        let fat = |cpus: &[u32]| {
            let mut head = 0xcafe_babe_u32.to_be_bytes().to_vec();
            head.extend((cpus.len() as u32).to_be_bytes());
            for cpu in cpus {
                head.extend(cpu.to_be_bytes());
                head.extend([0; 16]);
            }
            head
        };
        assert!(has_arm64(&thin(CPU_TYPE_ARM64)));
        assert!(!has_arm64(&thin(0x0100_0007)));
        assert!(has_arm64(&fat(&[0x0100_0007, CPU_TYPE_ARM64])));
        assert!(!has_arm64(&fat(&[0x0100_0007])));
        assert!(!has_arm64(b"#!/bin/sh\n"));
        assert!(has_arm64(&fs::read("/usr/bin/true").unwrap()));
    }

    fn version(app: &Path) -> String {
        plist_value(&app.join("Contents/Info.plist"), "CFBundleVersion").unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn installed_and_update(root: &Path) -> (PathBuf, PathBuf) {
        let installed = bundle(&root.join("Applications"), TEST_ID, "0.1.0", 41);
        let update = bundle(&root.join("source"), TEST_ID, "0.2.0", 42);
        let archive = root.join("TableBricks.zip");
        zip(&update, &archive);
        (installed, archive)
    }

    fn no_relaunch() -> Result<(), InstallError> {
        Ok(())
    }

    #[test]
    fn a_zip_stages_beside_the_app_and_swaps_in() {
        let root = scratch();
        let (installed, archive) = installed_and_update(root.path());
        let lookalike = installed.with_file_name(format!("{STAGING_PREFIX}42"));
        fs::create_dir_all(lookalike.join("Troy")).unwrap();

        let staged = stage(&archive, &installed, &expected("0.2.0", 42)).unwrap();
        assert_ne!(staged.folder, lookalike);
        assert!(lookalike.join("Troy").exists());
        assert_eq!(staged.installed, fs::canonicalize(&installed).unwrap());

        apply_with(&staged, 41, &swap, no_relaunch).unwrap();
        assert_eq!(version(&installed), "42");
        assert_eq!(version(&staged.app), "41");

        remove_leftovers(&installed);
        assert!(staged.folder.exists());
        let folder = staged.folder.clone();
        drop(staged);
        remove_leftovers(&installed);
        assert!(!folder.exists());
        assert!(lookalike.join("Troy").exists());
        assert_eq!(version(&installed), "42");
    }

    #[test]
    fn a_rejected_update_leaves_nothing_behind() {
        let root = scratch();
        let installed = bundle(&root.path().join("Applications"), TEST_ID, "0.1.0", 41);
        let update = bundle(&root.path().join("source"), "edu.greendale.tablebricks", "0.2.0", 42);
        let archive = root.path().join("TableBricks.zip");
        zip(&update, &archive);
        let got = stage(&archive, &installed, &expected("0.2.0", 42));
        assert!(matches!(got, Err(InstallError::Rejected(_))), "{got:?}");
        assert_eq!(names(installed.parent().unwrap()), ["TableBricks.app"]);

        fs::write(&archive, b"not a zip").unwrap();
        assert!(stage(&archive, &installed, &expected("0.2.0", 42)).is_err());
        assert_eq!(names(installed.parent().unwrap()), ["TableBricks.app"]);
    }

    #[test]
    fn cleanup_removes_only_this_installs_free_staging_folders() {
        let root = scratch();
        let (installed, archive) = installed_and_update(root.path());
        let parent = installed.parent().unwrap().to_path_buf();
        let copy = parent.join("TableBricks Copy.app");
        fs::create_dir_all(&copy).unwrap();
        fs::create_dir_all(parent.join("Greendale.app/Contents")).unwrap();
        fs::create_dir_all(parent.join(".tablebricks-update-7/Contents")).unwrap();
        fs::create_dir_all(parent.join(".tablebricks-update-8")).unwrap();
        fs::write(parent.join(".tablebricks-update-8").join(RECEIPT), b"Pierce").unwrap();
        fs::write(parent.join(".tablebricks-update-9"), b"file").unwrap();

        let ours = stage(&archive, &installed, &expected("0.2.0", 42)).unwrap();
        let theirs = stage(&archive, &copy, &expected("0.2.0", 42)).unwrap();
        let held = stage(&archive, &installed, &expected("0.2.0", 42)).unwrap();
        let (ours_folder, theirs_folder) = (ours.folder.clone(), theirs.folder.clone());
        drop(ours);
        drop(theirs);
        let other = fs::File::open(held.folder.join(RECEIPT)).unwrap();
        let held_folder = held.folder.clone();
        drop(held);
        rustix::fs::flock(&other, FlockOperation::NonBlockingLockExclusive).unwrap();

        remove_leftovers(&installed);
        assert!(!ours_folder.exists());
        assert!(theirs_folder.exists());
        assert!(held_folder.exists());

        drop(other);
        remove_leftovers(&installed);
        assert!(!held_folder.exists());
        remove_leftovers(&copy);
        assert!(!theirs_folder.exists());
        assert_eq!(
            names(&parent),
            [
                ".tablebricks-update-7",
                ".tablebricks-update-8",
                ".tablebricks-update-9",
                "Greendale.app",
                "TableBricks Copy.app",
                "TableBricks.app"
            ]
        );
        assert!(remove_staging_folder(&installed).is_err());
    }

    #[test]
    fn a_tampered_or_replaced_staged_app_is_refused_at_restart() {
        let root = scratch();
        let (installed, archive) = installed_and_update(root.path());

        let tampered = stage(&archive, &installed, &expected("0.2.0", 42)).unwrap();
        fs::write(tampered.app.join("Contents/MacOS/TableBricks"), b"Chang was here").unwrap();
        let got = apply_with(&tampered, 41, &swap, no_relaunch);
        assert!(matches!(got, Err(ApplyError::NotApplied(InstallError::Rejected(_)))));
        assert_eq!(version(&installed), "41");

        let relabeled = stage(&archive, &installed, &expected("0.2.0", 42)).unwrap();
        fs::remove_file(relabeled.folder.join(RECEIPT)).unwrap();
        fs::write(relabeled.folder.join(RECEIPT), b"{}").unwrap();
        let got = apply_with(&relabeled, 41, &swap, no_relaunch);
        assert!(matches!(got, Err(ApplyError::NotApplied(_))));
        assert_eq!(version(&installed), "41");
        discard(&relabeled);
        assert!(relabeled.folder.exists());
    }

    #[test]
    fn a_failed_relaunch_undoes_the_swap_or_reports_the_stranded_app() {
        let root = scratch();
        let (installed, archive) = installed_and_update(root.path());
        let no_launcher = || Err(InstallError::Failed("no launcher".to_owned()));

        let staged = stage(&archive, &installed, &expected("0.2.0", 42)).unwrap();
        let got = apply_with(&staged, 41, &swap, no_launcher);
        assert!(matches!(got, Err(ApplyError::NotApplied(_))));
        assert_eq!(version(&installed), "41");

        let swaps = AtomicU32::new(0);
        let undo_fails = |a: &Path, b: &Path| match swaps.fetch_add(1, Ordering::SeqCst) {
            0 => swap(a, b),
            _ => Err(InstallError::Failed("volume went away".to_owned())),
        };
        let got = apply_with(&staged, 41, &undo_fails, no_launcher);
        assert!(matches!(got, Err(ApplyError::Stranded { .. })));
        assert_eq!(version(&installed), "42");
        assert_eq!(version(&staged.app), "41");
    }

    #[test]
    fn translocated_and_read_only_apps_are_not_replaceable() {
        let root = scratch();
        let app = root.path().join(crate::APP_NAME);
        fs::create_dir_all(&app).unwrap();
        assert!(replaceable(&app));
        assert!(!replaceable(&root.path().join("AppTranslocation/x/TableBricks.app")));
        assert!(!replaceable(Path::new("/System/Applications/Calculator.app")));
        assert!(!replaceable(Path::new(crate::APP_NAME)));
    }

    #[test]
    fn the_relauncher_waits_for_the_old_process() {
        let root = scratch();
        let marker = root.path().join("relaunched");
        let mut old = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let started = Instant::now();
        run_after_exit(
            old.id(),
            &[OsString::from("/usr/bin/touch"), marker.clone().into_os_string()],
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!marker.exists());
        old.wait().unwrap();
        while !marker.exists() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(marker.exists());
    }

    #[test]
    fn make_writable_unlocks_unreadable_directory_before_removal() {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch();
        let locked = root.path().join(format!("{STAGING_PREFIX}99"));
        let nested = locked.join("unpack/TableBricks.app");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("Info.plist"), b"greendale").unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        remove_staging_folder(&locked).unwrap();
        assert!(!locked.exists());
    }

    #[test]
    fn relaunch_failure_and_timeout_record_log_and_marker() {
        let root = scratch();
        let state_dir = root.path().join("state");
        let installed = root.path().join("Applications/TableBricks.app");
        let other_installed = root.path().join("Applications/TableBricks Copy.app");
        let backup = root.path().join("Applications/.tablebricks-update-42/unpack/TableBricks.app");

        assert_ne!(
            relaunch_marker_path(&state_dir, &installed),
            relaunch_marker_path(&state_dir, &other_installed)
        );

        let mut exited = Command::new("/usr/bin/true").spawn().unwrap();
        exited.wait().unwrap();
        run_after_exit_with_wait(
            exited.id(),
            &[OsString::from("/usr/bin/false")],
            20,
            Some(RelaunchDiag {
                version: "0.2.42",
                target_build: 42,
                installed: &installed,
                backup_path: &backup,
                state_dir: &state_dir,
            }),
        )
        .unwrap();

        let failure = load_relaunch_failure(&state_dir, &installed).expect("pending marker written");
        assert_eq!(failure.build, 42);
        assert_eq!(failure.backup_path, backup);
        assert!(load_relaunch_failure(&state_dir, &other_installed).is_none());

        let log_path = failure.log_path.clone();
        let started = Instant::now();
        let log = loop {
            let text = fs::read_to_string(&log_path).unwrap_or_default();
            if text.contains("relaunch command failed with exit code 1") {
                break text;
            }
            assert!(started.elapsed() < Duration::from_secs(5), "log missing exit failure: {text}");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(log.contains(&backup.display().to_string()), "{log}");

        run_after_exit_with_wait(
            exited.id(),
            &[OsString::from("/usr/bin/true")],
            20,
            Some(RelaunchDiag {
                version: "0.2.42",
                target_build: 42,
                installed: &installed,
                backup_path: &backup,
                state_dir: &state_dir,
            }),
        )
        .unwrap();
        let second = load_relaunch_failure(&state_dir, &installed).expect("second pending marker");
        assert_ne!(second.log_path, log_path);
        assert!(log_path.exists());
        assert!(second.log_path.exists());

        let other_marker = relaunch_marker_path(&state_dir, &other_installed);
        fs::write(&other_marker, b"{}").unwrap();
        let build_43_log = create_relaunch_log(&state_dir, &installed, 43).unwrap().0;
        let lock_path = relaunch_lock_path(&state_dir, &installed);
        let assert_lock_held = || {
            let probe = fs::OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
            assert!(
                rustix::fs::flock(&probe, FlockOperation::NonBlockingLockExclusive).is_err(),
                "per-bundle relaunch lock must remain held across cleanup"
            );
        };
        let mut cleaned = false;
        assert!(
            reconcile_relaunch_on_startup(&state_dir, &installed, 42, || {
                assert_lock_held();
                cleaned = true;
            })
            .is_none()
        );
        assert!(cleaned);
        assert!(load_relaunch_failure(&state_dir, &installed).is_none());
        assert!(!log_path.exists());
        assert!(!second.log_path.exists());
        assert!(build_43_log.exists(), "log for higher build 43 must survive build 42 cleanup");
        assert!(other_marker.exists());

        let mut no_marker_cleaned = false;
        assert!(
            reconcile_relaunch_on_startup(&state_dir, &installed, 42, || {
                assert_lock_held();
                no_marker_cleaned = true;
            })
            .is_none()
        );
        assert!(no_marker_cleaned);

        let blocked_state = root.path().join("not-a-directory");
        fs::write(&blocked_state, b"file").unwrap();
        let mut skipped_unlocked = true;
        assert!(
            reconcile_relaunch_on_startup(&blocked_state, &installed, 42, || {
                skipped_unlocked = false;
            })
            .is_none()
        );
        assert!(skipped_unlocked, "cleanup must never run when state dir cannot be locked");

        run_after_exit_with_wait(
            exited.id(),
            &[OsString::from("/usr/bin/true")],
            20,
            Some(RelaunchDiag {
                version: "0.2.43",
                target_build: 43,
                installed: &installed,
                backup_path: &backup,
                state_dir: &state_dir,
            }),
        )
        .unwrap();
        let racing = load_relaunch_failure(&state_dir, &installed).unwrap();
        let mut skipped_cleanup = true;
        let seen = reconcile_relaunch_on_startup(&state_dir, &installed, 42, || {
            skipped_cleanup = false;
        })
        .expect("must report build 43");
        assert!(skipped_cleanup, "cleanup must not run when higher-build marker is active");
        assert_eq!(seen.build, 43);
        assert!(load_relaunch_failure(&state_dir, &installed).is_some());
        assert!(racing.log_path.exists());
        let mut confirmed_cleanup = false;
        assert!(
            reconcile_relaunch_on_startup(&state_dir, &installed, 43, || {
                assert_lock_held();
                confirmed_cleanup = true;
            })
            .is_none()
        );
        assert!(confirmed_cleanup);
        assert!(load_relaunch_failure(&state_dir, &installed).is_none());
        assert!(!racing.log_path.exists());
        assert!(!build_43_log.exists());

        let state_crash = root.path().join("state-crash");
        let done = root.path().join("launch-done");
        run_after_exit_with_wait(
            exited.id(),
            &[OsString::from("/usr/bin/touch"), done.clone().into_os_string()],
            20,
            Some(RelaunchDiag {
                version: "0.2.42",
                target_build: 42,
                installed: &installed,
                backup_path: &backup,
                state_dir: &state_crash,
            }),
        )
        .unwrap();
        let started = Instant::now();
        while !done.exists() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(done.exists());
        let pending = load_relaunch_failure(&state_crash, &installed).expect("pending marker must remain");
        assert!(pending.reason.contains("did not confirm startup"), "{pending:?}");

        let state_timeout = root.path().join("state-timeout");
        let mut sleeper = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        run_after_exit_with_wait(
            sleeper.id(),
            &[OsString::from("/usr/bin/true")],
            2,
            Some(RelaunchDiag {
                version: "0.2.42",
                target_build: 42,
                installed: &installed,
                backup_path: &backup,
                state_dir: &state_timeout,
            }),
        )
        .unwrap();
        let first_timeout = load_relaunch_failure(&state_timeout, &installed).unwrap();

        clear_relaunch_failure(&state_timeout, &installed);
        run_after_exit_with_wait(
            exited.id(),
            &[OsString::from("/usr/bin/false")],
            20,
            Some(RelaunchDiag {
                version: "0.2.43",
                target_build: 43,
                installed: &installed,
                backup_path: &backup,
                state_dir: &state_timeout,
            }),
        )
        .unwrap();
        let newer = load_relaunch_failure(&state_timeout, &installed).unwrap();
        assert_ne!(newer.log_path, first_timeout.log_path);

        let started = Instant::now();
        let timeout_log = loop {
            let text = fs::read_to_string(&first_timeout.log_path).unwrap_or_default();
            if text.contains("relaunch timed out") {
                break text;
            }
            assert!(started.elapsed() < Duration::from_secs(5), "timeout log missing: {text}");
            std::thread::sleep(Duration::from_millis(25));
        };
        drop(sleeper.kill());
        drop(sleeper.wait());

        assert!(timeout_log.contains("relaunch timed out"), "{timeout_log}");
        let latest = load_relaunch_failure(&state_timeout, &installed).expect("newer marker untouched");
        assert_eq!(latest.build, 43);
        let newer_log = fs::read_to_string(&newer.log_path).unwrap_or_default();
        assert!(!newer_log.contains("relaunch timed out"), "{newer_log}");
    }

    #[test]
    fn ditto_bundle_with_intra_bundle_symlink_chain_passes_validate_zip() {
        let root = scratch();
        let app = bundle(&root.path().join("src"), TEST_ID, "0.6.8", 42);
        let versions = app.join("Contents/Versions");
        fs::create_dir_all(versions.join("A")).unwrap();
        fs::write(versions.join("A/Greendale"), b"troy").unwrap();
        std::os::unix::fs::symlink("A", versions.join("Current")).unwrap();
        std::os::unix::fs::symlink("Versions/Current/Greendale", app.join("Contents/Greendale")).unwrap();
        let archive = root.path().join("bundle.zip");
        zip(&app, &archive);
        validate_zip(&archive).unwrap();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod zip_validation_tests {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    use super::*;

    struct ZipEntrySpec<'a> {
        name: &'a str,
        method: u16,
        comp_data: Vec<u8>,
        comp_size_override: Option<u64>,
        uncomp_size: u64,
        ext_attrs: u32,
        local_offset_override: Option<u64>,
    }

    fn write_zip(path: &Path, entries: &[ZipEntrySpec<'_>]) {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for entry in entries {
            let local_off = entry.local_offset_override.unwrap_or(out.len() as u64);
            let comp_size = entry.comp_size_override.unwrap_or(entry.comp_data.len() as u64);
            let use_z64_sizes = comp_size >= u64::from(u32::MAX) || entry.uncomp_size >= u64::from(u32::MAX);
            let use_z64_off = local_off >= u64::from(u32::MAX);

            if entry.local_offset_override.is_none() {
                out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&entry.method.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&(comp_size.min(u64::from(u32::MAX)) as u32).to_le_bytes());
                out.extend_from_slice(&(entry.uncomp_size.min(u64::from(u32::MAX)) as u32).to_le_bytes());
                out.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(entry.name.as_bytes());
                out.extend_from_slice(&entry.comp_data);
            }

            let mut extra = Vec::new();
            if use_z64_sizes || use_z64_off {
                let mut payload = Vec::new();
                if use_z64_sizes {
                    payload.extend_from_slice(&entry.uncomp_size.to_le_bytes());
                    payload.extend_from_slice(&comp_size.to_le_bytes());
                }
                if use_z64_off {
                    payload.extend_from_slice(&local_off.to_le_bytes());
                }
                extra.extend_from_slice(&0x0001u16.to_le_bytes());
                extra.extend_from_slice(&(payload.len() as u16).to_le_bytes());
                extra.extend_from_slice(&payload);
            }

            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&0x031eu16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&entry.method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            let cd_comp = if use_z64_sizes { u32::MAX } else { comp_size as u32 };
            let cd_uncomp = if use_z64_sizes { u32::MAX } else { entry.uncomp_size as u32 };
            let cd_off = if use_z64_off { u32::MAX } else { local_off as u32 };
            cd.extend_from_slice(&cd_comp.to_le_bytes());
            cd.extend_from_slice(&cd_uncomp.to_le_bytes());
            cd.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&entry.ext_attrs.to_le_bytes());
            cd.extend_from_slice(&cd_off.to_le_bytes());
            cd.extend_from_slice(entry.name.as_bytes());
            cd.extend_from_slice(&extra);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        fs::write(path, out).unwrap();
    }

    fn symlink_entry<'a>(name: &'a str, target: &str) -> ZipEntrySpec<'a> {
        let bytes = target.as_bytes().to_vec();
        let len = bytes.len() as u64;
        ZipEntrySpec {
            name,
            method: 0,
            comp_data: bytes,
            comp_size_override: None,
            uncomp_size: len,
            ext_attrs: 0o120_755u32 << 16,
            local_offset_override: None,
        }
    }

    #[test]
    fn validate_zip_accepts_intra_bundle_symlink_chain() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("valid.zip");
        write_zip(
            &zip,
            &[
                symlink_entry("TableBricks.app/Contents/Versions/Current", "A"),
                symlink_entry("TableBricks.app/Contents/Greendale", "Versions/Current/Greendale"),
            ],
        );
        validate_zip(&zip).unwrap();
    }

    #[test]
    fn validate_zip_rejects_symlink_escapes_cycles_and_root_symlink() {
        let dir = tempfile::tempdir().unwrap();

        let cases = [
            (
                "chained dir escape",
                vec![
                    symlink_entry("TableBricks.app/Contents/A", ".."),
                    symlink_entry("TableBricks.app/Contents/A/B", ".."),
                ],
            ),
            (
                "target references earlier symlink",
                vec![
                    symlink_entry("TableBricks.app/Contents/A", ".."),
                    symlink_entry("TableBricks.app/Contents/MacOS/Sub/B", "../../A/../../escape"),
                ],
            ),
            (
                "ascii case alias traverses symlink",
                vec![
                    symlink_entry("TableBricks.app/Contents/A", ".."),
                    symlink_entry("TableBricks.app/Contents/a/B", ".."),
                ],
            ),
            (
                "symlink cycle",
                vec![
                    symlink_entry("TableBricks.app/Contents/A", "B"),
                    symlink_entry("TableBricks.app/Contents/B", "A"),
                ],
            ),
            (
                "root bundle symlink",
                vec![symlink_entry("TableBricks.app", "Other.app")],
            ),
        ];

        for (label, entries) in cases {
            let zip = dir.path().join(format!("{}.zip", label.replace(' ', "-")));
            write_zip(&zip, &entries);
            let err = validate_zip(&zip).expect_err(label);
            assert!(matches!(err, InstallError::Rejected(_)), "{label}: {err:?}");
        }
    }

    #[test]
    fn validate_zip_rejects_oversized_symlink_offset_overflow_and_large_cd() {
        let dir = tempfile::tempdir().unwrap();

        let mut bad_sym = symlink_entry("TableBricks.app/Contents/Link", "hello");
        bad_sym.comp_data = vec![b'x'; 5000];
        let bad_sym_zip = dir.path().join("bad-sym.zip");
        write_zip(&bad_sym_zip, &[bad_sym]);
        assert!(matches!(
            validate_zip(&bad_sym_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("unsupported symlink entry")
        ));

        let overflow_zip = dir.path().join("overflow.zip");
        write_zip(
            &overflow_zip,
            &[ZipEntrySpec {
                name: "TableBricks.app/Contents/MacOS/TableBricks",
                method: 0,
                comp_data: Vec::new(),
                comp_size_override: Some(0),
                uncomp_size: 0,
                ext_attrs: 0o100_644u32 << 16,
                local_offset_override: Some(u64::MAX - 10),
            }],
        );
        assert!(matches!(validate_zip(&overflow_zip), Err(InstallError::Rejected(_))));

        // Craft a minimal ZIP64 EOCD declaring cd_size > MAX_CENTRAL_DIR_BYTES without allocating it.
        let mut huge_cd = Vec::new();
        huge_cd.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
        huge_cd.extend_from_slice(&44u64.to_le_bytes());
        huge_cd.extend_from_slice(&0u16.to_le_bytes());
        huge_cd.extend_from_slice(&0u16.to_le_bytes());
        huge_cd.extend_from_slice(&0u32.to_le_bytes());
        huge_cd.extend_from_slice(&0u32.to_le_bytes());
        huge_cd.extend_from_slice(&0u64.to_le_bytes());
        huge_cd.extend_from_slice(&0u64.to_le_bytes());
        huge_cd.extend_from_slice(&(MAX_CENTRAL_DIR_BYTES + 1).to_le_bytes());
        huge_cd.extend_from_slice(&0u64.to_le_bytes());
        huge_cd.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        huge_cd.extend_from_slice(&0u32.to_le_bytes());
        huge_cd.extend_from_slice(&0u64.to_le_bytes());
        huge_cd.extend_from_slice(&1u32.to_le_bytes());
        huge_cd.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        huge_cd.extend_from_slice(&0u16.to_le_bytes());
        huge_cd.extend_from_slice(&0u16.to_le_bytes());
        huge_cd.extend_from_slice(&0xFFFFu16.to_le_bytes());
        huge_cd.extend_from_slice(&0xFFFFu16.to_le_bytes());
        huge_cd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        huge_cd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        huge_cd.extend_from_slice(&0u16.to_le_bytes());
        let huge_cd_zip = dir.path().join("huge-cd.zip");
        fs::write(&huge_cd_zip, huge_cd).unwrap();
        assert!(matches!(
            validate_zip(&huge_cd_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("central directory too large")
        ));
    }

    #[test]
    fn validate_zip_rejects_non_ascii_entry_and_symlink_target() {
        let dir = tempfile::tempdir().unwrap();

        let non_ascii_entry = dir.path().join("non-ascii-entry.zip");
        write_zip(
            &non_ascii_entry,
            &[ZipEntrySpec {
                name: "TableBricks.app/Contents/caf\u{00e9}",
                method: 0,
                comp_data: Vec::new(),
                comp_size_override: None,
                uncomp_size: 0,
                ext_attrs: 0o100_644u32 << 16,
                local_offset_override: None,
            }],
        );
        assert!(matches!(
            validate_zip(&non_ascii_entry),
            Err(InstallError::Rejected(msg)) if msg.contains("non-ASCII entry path")
        ));

        let non_ascii_target = dir.path().join("non-ascii-target.zip");
        write_zip(
            &non_ascii_target,
            &[symlink_entry("TableBricks.app/Contents/Link", "caf\u{00e9}")],
        );
        assert!(matches!(
            validate_zip(&non_ascii_target),
            Err(InstallError::Rejected(msg)) if msg.contains("non-ASCII symlink target")
        ));
    }

    #[test]
    fn validate_zip_rejects_deflated_size_lie() {
        let dir = tempfile::tempdir().unwrap();
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&vec![b'A'; 1024]).unwrap();
        let compressed = enc.finish().unwrap();
        let zip = dir.path().join("bomb.zip");
        write_zip(
            &zip,
            &[ZipEntrySpec {
                name: "TableBricks.app/Contents/Resources/bomb.bin",
                method: 8,
                comp_data: compressed,
                comp_size_override: None,
                uncomp_size: 10,
                ext_attrs: 0o100_644u32 << 16,
                local_offset_override: None,
            }],
        );
        assert!(matches!(validate_zip(&zip), Err(InstallError::Rejected(_))));
    }

    #[test]
    fn validate_zip_rejects_eocd_zip64_cd_and_local_header_differentials() {
        let dir = tempfile::tempdir().unwrap();
        let base_zip = dir.path().join("base.zip");
        write_zip(
            &base_zip,
            &[ZipEntrySpec {
                name: "TableBricks.app/Contents/Safe",
                method: 0,
                comp_data: b"troy".to_vec(),
                comp_size_override: None,
                uncomp_size: 4,
                ext_attrs: 0o100_644u32 << 16,
                local_offset_override: None,
            }],
        );
        let base = fs::read(&base_zip).unwrap();
        let eocd_off = base.len() - 22;
        let cd_off = u32::from_le_bytes(base[eocd_off + 16..eocd_off + 20].try_into().unwrap()) as usize;

        // 1. Trailing garbage after EOCD (mismatched comment_len).
        let mut trailing = base.clone();
        trailing.extend_from_slice(b"junk");
        let trailing_zip = dir.path().join("trailing-eocd.zip");
        fs::write(&trailing_zip, trailing).unwrap();
        assert!(matches!(
            validate_zip(&trailing_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("missing ZIP end-of-central-directory")
        ));

        // 2. Multi-disk EOCD.
        let mut multi_disk = base.clone();
        multi_disk[eocd_off + 4..eocd_off + 6].copy_from_slice(&1u16.to_le_bytes());
        let multi_disk_zip = dir.path().join("multi-disk.zip");
        fs::write(&multi_disk_zip, multi_disk).unwrap();
        assert!(matches!(
            validate_zip(&multi_disk_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("multi-disk ZIP archive")
        ));

        // 3. Mismatched entries_on_disk != entries_total.
        let mut bad_count = base.clone();
        bad_count[eocd_off + 8..eocd_off + 10].copy_from_slice(&2u16.to_le_bytes());
        let bad_count_zip = dir.path().join("bad-count.zip");
        fs::write(&bad_count_zip, bad_count).unwrap();
        assert!(matches!(
            validate_zip(&bad_count_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("central directory entry count mismatch")
        ));

        // 4. Trailing bytes inside central directory.
        let mut cd_tail = base[..cd_off].to_vec();
        let cd_bytes = &base[cd_off..eocd_off];
        cd_tail.extend_from_slice(cd_bytes);
        cd_tail.extend_from_slice(&[0u8; 4]);
        let mut cd_tail_eocd = base[eocd_off..].to_vec();
        let new_cd_size = (cd_bytes.len() + 4) as u32;
        cd_tail_eocd[12..16].copy_from_slice(&new_cd_size.to_le_bytes());
        cd_tail.extend_from_slice(&cd_tail_eocd);
        let cd_tail_zip = dir.path().join("cd-tail.zip");
        fs::write(&cd_tail_zip, cd_tail).unwrap();
        assert!(matches!(
            validate_zip(&cd_tail_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("trailing data in central directory")
        ));

        // 5. Local header filename mismatch.
        let mut bad_name = base.clone();
        bad_name[30..30 + "TableBricks.app/Contents/Safe".len()]
            .copy_from_slice(b"TableBricks.app/Contents/Evil");
        let bad_name_zip = dir.path().join("bad-name.zip");
        fs::write(&bad_name_zip, bad_name).unwrap();
        assert!(matches!(
            validate_zip(&bad_name_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("local header name mismatch")
        ));

        // 6. Local header CRC-32 mismatch when bit 3 is clear.
        let mut bad_crc = base.clone();
        bad_crc[14..18].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let bad_crc_zip = dir.path().join("bad-crc.zip");
        fs::write(&bad_crc_zip, bad_crc).unwrap();
        assert!(matches!(
            validate_zip(&bad_crc_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("local header CRC-32 mismatch")
        ));

        // 7. Local header size mismatch when bit 3 is clear.
        let mut bad_size = base.clone();
        bad_size[22..26].copy_from_slice(&99u32.to_le_bytes());
        let bad_size_zip = dir.path().join("bad-size.zip");
        fs::write(&bad_size_zip, bad_size).unwrap();
        assert!(matches!(
            validate_zip(&bad_size_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("local header size mismatch")
        ));

        // 8. Local header flags mismatch (LFH bit 3 set, CD bit 3 clear).
        let mut bad_flags = base.clone();
        bad_flags[6..8].copy_from_slice(&0x0008u16.to_le_bytes());
        let bad_flags_zip = dir.path().join("bad-flags.zip");
        fs::write(&bad_flags_zip, bad_flags).unwrap();
        assert!(matches!(
            validate_zip(&bad_flags_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("local header flags mismatch")
        ));

        // 9. Bit-3 data descriptor entry with non-zero mismatched local size.
        let mut dd_bad = base.clone();
        dd_bad[6..8].copy_from_slice(&0x0008u16.to_le_bytes());
        dd_bad[14..22].fill(0);
        dd_bad[22..26].copy_from_slice(&99u32.to_le_bytes());
        dd_bad[cd_off + 8..cd_off + 10].copy_from_slice(&0x0008u16.to_le_bytes());
        let dd_bad_zip = dir.path().join("data-desc-bad.zip");
        fs::write(&dd_bad_zip, dd_bad).unwrap();
        assert!(matches!(
            validate_zip(&dd_bad_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("local header size mismatch")
        ));

        // 10. Mixed-sentinel local ZIP64 extra field with conflicting non-sentinel local size.
        let entry_name = b"TableBricks.app/Contents/Safe";
        let mut local_extra = Vec::new();
        local_extra.extend_from_slice(&0x0001u16.to_le_bytes());
        local_extra.extend_from_slice(&16u16.to_le_bytes());
        local_extra.extend_from_slice(&4u64.to_le_bytes());
        local_extra.extend_from_slice(&4u64.to_le_bytes());
        let mut mixed_z64 = Vec::new();
        mixed_z64.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        mixed_z64.extend_from_slice(&20u16.to_le_bytes());
        mixed_z64.extend_from_slice(&0u16.to_le_bytes());
        mixed_z64.extend_from_slice(&0u16.to_le_bytes());
        mixed_z64.extend_from_slice(&0u32.to_le_bytes());
        mixed_z64.extend_from_slice(&0u32.to_le_bytes());
        mixed_z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        mixed_z64.extend_from_slice(&99u32.to_le_bytes());
        mixed_z64.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
        mixed_z64.extend_from_slice(&(local_extra.len() as u16).to_le_bytes());
        mixed_z64.extend_from_slice(entry_name);
        mixed_z64.extend_from_slice(&local_extra);
        mixed_z64.extend_from_slice(b"troy");
        let mixed_cd_off = mixed_z64.len() as u32;
        mixed_z64.extend_from_slice(cd_bytes);
        mixed_z64.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        mixed_z64.extend_from_slice(&0u16.to_le_bytes());
        mixed_z64.extend_from_slice(&0u16.to_le_bytes());
        mixed_z64.extend_from_slice(&1u16.to_le_bytes());
        mixed_z64.extend_from_slice(&1u16.to_le_bytes());
        mixed_z64.extend_from_slice(&(cd_bytes.len() as u32).to_le_bytes());
        mixed_z64.extend_from_slice(&mixed_cd_off.to_le_bytes());
        mixed_z64.extend_from_slice(&0u16.to_le_bytes());
        let mixed_z64_zip = dir.path().join("mixed-z64-local.zip");
        fs::write(&mixed_z64_zip, mixed_z64).unwrap();
        assert!(matches!(
            validate_zip(&mixed_z64_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("local header size mismatch")
        ));

        // 11. Conflicting ZIP64 locator + EOCD paired with a non-sentinel classic EOCD.
        let mut hidden_z64 = base[..eocd_off].to_vec();
        let z64_off = hidden_z64.len() as u64;
        hidden_z64.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
        hidden_z64.extend_from_slice(&44u64.to_le_bytes());
        hidden_z64.extend_from_slice(&0u16.to_le_bytes());
        hidden_z64.extend_from_slice(&0u16.to_le_bytes());
        hidden_z64.extend_from_slice(&0u32.to_le_bytes());
        hidden_z64.extend_from_slice(&0u32.to_le_bytes());
        hidden_z64.extend_from_slice(&0u64.to_le_bytes());
        hidden_z64.extend_from_slice(&0u64.to_le_bytes());
        hidden_z64.extend_from_slice(&(cd_bytes.len() as u64).to_le_bytes());
        hidden_z64.extend_from_slice(&(cd_off as u64).to_le_bytes());
        hidden_z64.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        hidden_z64.extend_from_slice(&0u32.to_le_bytes());
        hidden_z64.extend_from_slice(&z64_off.to_le_bytes());
        hidden_z64.extend_from_slice(&1u32.to_le_bytes());
        hidden_z64.extend_from_slice(&base[eocd_off..]);
        let hidden_z64_zip = dir.path().join("hidden-z64.zip");
        fs::write(&hidden_z64_zip, &hidden_z64).unwrap();
        assert!(matches!(
            validate_zip(&hidden_z64_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("ZIP64 end-of-central-directory mismatch")
        ));

        let comment_len = hidden_z64.len();
        hidden_z64[comment_len - 2..comment_len].copy_from_slice(&u16::MAX.to_le_bytes());
        hidden_z64.extend(std::iter::repeat_n(b'A', usize::from(u16::MAX)));
        let hidden_z64_max_comment_zip = dir.path().join("hidden-z64-max-comment.zip");
        fs::write(&hidden_z64_max_comment_zip, &hidden_z64).unwrap();
        assert!(matches!(
            validate_zip(&hidden_z64_max_comment_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("ZIP64 end-of-central-directory mismatch")
        ));

        // 12. Malformed ZIP64 records (rec_size < 44, mismatched entries, locator total disks = 2).
        let build_z64 = |rec_size: u64, on_disk: u64, total: u64, loc_disks: u32| {
            let mut buf = Vec::new();
            buf.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
            buf.extend_from_slice(&rec_size.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&on_disk.to_le_bytes());
            buf.extend_from_slice(&total.to_le_bytes());
            buf.extend_from_slice(&0u64.to_le_bytes());
            buf.extend_from_slice(&0u64.to_le_bytes());
            buf.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u64.to_le_bytes());
            buf.extend_from_slice(&loc_disks.to_le_bytes());
            buf.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
            buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
            buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf
        };
        let z64_small_zip = dir.path().join("z64-small.zip");
        fs::write(&z64_small_zip, build_z64(43, 0, 0, 1)).unwrap();
        assert!(matches!(
            validate_zip(&z64_small_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("invalid ZIP64 end-of-central-directory")
        ));

        let z64_count_zip = dir.path().join("z64-count.zip");
        fs::write(&z64_count_zip, build_z64(44, 1, 2, 1)).unwrap();
        assert!(matches!(
            validate_zip(&z64_count_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("central directory entry count mismatch")
        ));

        let z64_disks_zip = dir.path().join("z64-disks.zip");
        fs::write(&z64_disks_zip, build_z64(44, 0, 0, 2)).unwrap();
        assert!(matches!(
            validate_zip(&z64_disks_zip),
            Err(InstallError::Rejected(msg)) if msg.contains("multi-disk ZIP archive")
        ));
    }
}
