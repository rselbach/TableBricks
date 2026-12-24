use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Once;

use chrono::Utc;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::connection::ConnectionProfile;
use crate::ids::{ConnectionId, SavedQueryId};

pub const STORE_SCHEMA_VERSION: u32 = 1;
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
pub const WORKSPACE_STATE_SCHEMA_VERSION: u32 = 1;

const APP_QUALIFIER: &str = "com";
const APP_ORGANIZATION: &str = "rselbach";
const APP_NAME: &str = "tablebricks";

pub(crate) fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from(APP_QUALIFIER, APP_ORGANIZATION, APP_NAME)
}

fn legacy_project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("dev", "tablebricks", "TableBricks")
}

/// Returns the platform configuration directory (`com.rselbach.tablebricks` on macOS).
pub fn config_dir() -> Option<PathBuf> {
    project_dirs().map(|d| d.config_dir().to_path_buf())
}

/// Returns the platform local data directory (`com.rselbach.tablebricks` on macOS).
pub fn data_local_dir() -> Option<PathBuf> {
    project_dirs().map(|d| d.data_local_dir().to_path_buf())
}

/// Migrates configuration and local data from the legacy `dev.tablebricks.TableBricks`
/// directories to `com.rselbach.tablebricks` once per process without overwriting newer files.
pub fn migrate_legacy_storage() {
    static MIGRATED: Once = Once::new();
    MIGRATED.call_once(|| {
        let (Some(legacy), Some(current)) = (legacy_project_dirs(), project_dirs()) else {
            return;
        };
        migrate_legacy_dir(legacy.config_dir(), current.config_dir());
        if legacy.data_local_dir() != legacy.config_dir()
            || current.data_local_dir() != current.config_dir()
        {
            migrate_legacy_dir(legacy.data_local_dir(), current.data_local_dir());
        }
    });
}

fn path_exists_or_symlink(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

fn migrate_legacy_dir(legacy: &Path, target: &Path) {
    if legacy == target {
        return;
    }
    let Ok(legacy_meta) = fs::symlink_metadata(legacy) else {
        return;
    };
    let legacy_is_symlink = legacy_meta.file_type().is_symlink();
    if !legacy_meta.is_dir() && !legacy_is_symlink {
        return;
    }

    match fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = target.parent()
                && !parent.as_os_str().is_empty()
                && fs::create_dir_all(parent).is_err()
            {
                return;
            }
            if fs::rename(legacy, target).is_ok() {
                return;
            }
        }
        Err(_) => return,
        Ok(_) => {}
    }

    if legacy_is_symlink {
        return;
    }

    if fs::metadata(target).is_ok_and(|m| m.is_dir()) {
        merge_legacy_entries(legacy, target);
        drop(fs::remove_dir(legacy));
    }
}

fn merge_legacy_entries(legacy: &Path, target: &Path) {
    let Ok(entries) = fs::read_dir(legacy) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        if file_name == "history.db-wal" || file_name == "history.db-shm" {
            continue;
        }
        if file_name == "history.db" {
            migrate_sqlite_group(legacy, target);
            continue;
        }
        let legacy_path = entry.path();
        let target_path = target.join(&file_name);
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if !path_exists_or_symlink(&target_path) {
                drop(fs::rename(&legacy_path, &target_path));
            } else if fs::metadata(&target_path).is_ok_and(|m| m.is_dir()) {
                merge_legacy_entries(&legacy_path, &target_path);
                drop(fs::remove_dir(&legacy_path));
            }
        } else if !path_exists_or_symlink(&target_path) {
            drop(fs::rename(&legacy_path, &target_path));
        }
    }
}

fn migrate_sqlite_group(legacy: &Path, target: &Path) {
    const DB_FILES: [&str; 3] = ["history.db", "history.db-wal", "history.db-shm"];
    if DB_FILES.iter().any(|name| path_exists_or_symlink(&target.join(name))) {
        return;
    }
    let legacy_db = legacy.join("history.db");
    let target_db = target.join("history.db");
    if fs::rename(&legacy_db, &target_db).is_err() {
        return;
    }
    let legacy_wal = legacy.join("history.db-wal");
    let target_wal = target.join("history.db-wal");
    let moved_wal = if path_exists_or_symlink(&legacy_wal) {
        if fs::rename(&legacy_wal, &target_wal).is_err() {
            drop(fs::rename(&target_db, &legacy_db));
            return;
        }
        true
    } else {
        false
    };
    let legacy_shm = legacy.join("history.db-shm");
    let target_shm = target.join("history.db-shm");
    if path_exists_or_symlink(&legacy_shm) && fs::rename(&legacy_shm, &target_shm).is_err() {
        if moved_wal {
            drop(fs::rename(&target_wal, &legacy_wal));
        }
        drop(fs::rename(&target_db, &legacy_db));
    }
}

/// Persisted theme appearance preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearancePreference {
    #[default]
    System,
    Light,
    Dark,
}

/// Persisted global application preferences stored in `settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_settings_version")]
    pub version: u32,
    #[serde(default)]
    pub appearance: AppearancePreference,
    #[serde(default = "default_record_query_history")]
    pub record_query_history: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_rail_width: Option<u16>,
}

const fn default_settings_version() -> u32 {
    SETTINGS_SCHEMA_VERSION
}

const fn default_record_query_history() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_SCHEMA_VERSION,
            appearance: AppearancePreference::System,
            record_query_history: true,
            session_rail_width: None,
        }
    }
}

/// Ordering options for the Connection Launcher list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Name,
    Env,
    LastConnected,
}

impl SortOrder {
    pub const ALL: [Self; 3] = [Self::Name, Self::Env, Self::LastConnected];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Env => "Environment",
            Self::LastConnected => "Recent",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.label().eq_ignore_ascii_case(label))
    }
}

/// Persisted connection profiles and folder metadata. Never contains passwords.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreData {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default)]
    pub connections: Vec<ConnectionProfile>,
}

const fn default_version() -> u32 {
    STORE_SCHEMA_VERSION
}

impl Default for StoreData {
    fn default() -> Self {
        Self {
            version: STORE_SCHEMA_VERSION,
            folders: Vec::new(),
            connections: Vec::new(),
        }
    }
}

impl StoreData {
    /// Inserts a new connection or updates an existing connection with the same ID.
    pub fn upsert(&mut self, profile: ConnectionProfile) {
        if let Some(folder) = &profile.folder {
            let trimmed = folder.trim();
            if !trimmed.is_empty() && !self.folders.iter().any(|f| f == trimmed) {
                self.folders.push(trimmed.to_owned());
            }
        }
        if let Some(existing) = self.connections.iter_mut().find(|c| c.id == profile.id) {
            *existing = profile;
        } else {
            self.connections.push(profile);
        }
    }

    /// Clones an existing connection with a new ID and a `" copy"` suffix directly after the original.
    pub fn duplicate(&mut self, id: ConnectionId) -> Option<ConnectionProfile> {
        let index = self.connections.iter().position(|c| c.id == id)?;
        let mut copy = self.connections[index].clone();
        copy.id = ConnectionId::new();
        copy.name = format!("{} copy", copy.name);
        copy.created_at = Utc::now();
        copy.last_connected_at = None;
        self.connections.insert(index + 1, copy.clone());
        Some(copy)
    }

    /// Removes a connection profile by ID. Returns `true` if a connection was removed.
    pub fn delete(&mut self, id: ConnectionId) -> bool {
        let before = self.connections.len();
        self.connections.retain(|c| c.id != id);
        self.connections.len() != before
    }

    /// Sorts stored connections in place using the selected sort order.
    pub fn sort(&mut self, order: SortOrder) {
        self.connections.sort_by(|a, b| match order {
            SortOrder::Name => cmp_name(a, b),
            SortOrder::Env => b.env.cmp(&a.env).then_with(|| cmp_name(a, b)),
            SortOrder::LastConnected => b
                .last_connected_at
                .cmp(&a.last_connected_at)
                .then_with(|| cmp_name(a, b)),
        });
    }

    /// Serializes connection profiles and folders to pretty JSON without credentials.
    pub fn export_json(&self) -> Result<String, StorageError> {
        serde_json::to_string_pretty(self).map_err(|e| StorageError::Serialize(e.to_string()))
    }

    /// Imports profiles from exported JSON, assigning fresh IDs when an ID already exists.
    pub fn import_json(&mut self, raw: &str) -> Result<usize, StorageError> {
        let imported: StoreData = serde_json::from_str(raw).map_err(|e| StorageError::Parse(e.to_string()))?;
        let mut added = 0;
        for mut profile in imported.connections {
            if self.connections.iter().any(|c| c.id == profile.id) {
                profile.id = ConnectionId::new();
            }
            self.upsert(profile);
            added += 1;
        }
        Ok(added)
    }
}

fn cmp_name(a: &ConnectionProfile, b: &ConnectionProfile) -> Ordering {
    a.name
        .to_ascii_lowercase()
        .cmp(&b.name.to_ascii_lowercase())
        .then_with(|| a.name.cmp(&b.name))
}

/// Atomic JSON persistence for connection profiles.
#[derive(Clone, Debug)]
pub struct ConnectionStore {
    path: PathBuf,
}

impl ConnectionStore {
    /// Resolves the platform configuration file path (`connections.json`).
    pub fn default_path() -> Result<PathBuf, StorageError> {
        Ok(config_dir().ok_or(StorageError::NoConfigDir)?.join("connections.json"))
    }

    /// Opens a store backed by the given path (used for custom paths and isolated tests).
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// Opens the default platform connection store.
    pub fn open_default() -> Result<Self, StorageError> {
        Ok(Self::at(Self::default_path()?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads saved connections from disk, returning empty defaults when the file does not exist yet.
    pub fn load(&self) -> Result<StoreData, StorageError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| StorageError::Parse(e.to_string())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                check_missing_or_dangling_symlink(&self.path, "connections file")?;
                Ok(StoreData::default())
            }
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    /// Moves an existing corrupt or unreadable store out of the way to a unique sibling backup path
    /// and initializes an empty store in its place.
    pub fn backup_and_reset(&self) -> Result<Option<PathBuf>, StorageError> {
        let backup_path = backup_existing_file(&self.path, "connections.json")?;
        if let Err(save_err) = self.save(&StoreData::default()) {
            if let Some(ref bp) = backup_path
                && let Err(restore_err) = fs::rename(bp, &self.path)
            {
                return Err(StorageError::Io(format!(
                    "{save_err}; also failed to restore backup from {}: {restore_err}",
                    bp.display()
                )));
            }
            return Err(save_err);
        }
        Ok(backup_path)
    }

    /// Atomically writes connection data via a temporary sibling file and rename.
    pub fn save(&self, data: &StoreData) -> Result<(), StorageError> {
        atomic_write_json(&self.path, data)
    }
}

fn backup_existing_file(path: &Path, default_name: &str) -> Result<Option<PathBuf>, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                return Err(StorageError::Io(format!(
                    "refusing to back up directory {}",
                    path.display()
                )));
            }
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(default_name);
            let stamp = Utc::now().timestamp_millis();
            let mut backup_path = None;
            for attempt in 0u32..1000 {
                let suffix = if attempt == 0 {
                    format!("{file_name}.backup-{stamp}")
                } else {
                    format!("{file_name}.backup-{stamp}-{attempt}")
                };
                let candidate = parent.join(suffix);
                match fs::symlink_metadata(&candidate) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        backup_path = Some(candidate);
                        break;
                    }
                    Ok(_) => continue,
                    Err(err) => return Err(StorageError::Io(err.to_string())),
                }
            }
            let backup_path = backup_path.ok_or_else(|| {
                StorageError::Io(format!("unable to allocate unique backup path for {file_name}"))
            })?;
            fs::rename(path, &backup_path).map_err(|e| StorageError::Io(e.to_string()))?;
            Ok(Some(backup_path))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StorageError::Io(err.to_string())),
    }
}

/// Atomic JSON persistence for global application settings.
#[derive(Clone, Debug)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// Resolves the platform settings file path (`settings.json`).
    pub fn default_path() -> Result<PathBuf, StorageError> {
        Ok(config_dir().ok_or(StorageError::NoConfigDir)?.join("settings.json"))
    }

    /// Opens a store backed by the given path (used for custom paths and isolated tests).
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// Opens the default platform settings store.
    pub fn open_default() -> Result<Self, StorageError> {
        Ok(Self::at(Self::default_path()?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads saved settings from disk, returning defaults if the file does not exist yet.
    pub fn load(&self) -> Result<AppSettings, StorageError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| StorageError::Parse(e.to_string())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                check_missing_or_dangling_symlink(&self.path, "settings file")?;
                Ok(AppSettings::default())
            }
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    /// Atomically writes settings via a temporary sibling file and rename.
    pub fn save(&self, settings: &AppSettings) -> Result<(), StorageError> {
        atomic_write_json(&self.path, settings)
    }

    /// Moves an existing unreadable or corrupt settings file to a unique sibling backup path
    /// before saving `settings`, restoring the backup if saving fails.
    pub fn backup_and_save(&self, settings: &AppSettings) -> Result<Option<PathBuf>, StorageError> {
        let backup_path = backup_existing_file(&self.path, "settings.json")?;
        if let Err(save_err) = self.save(settings) {
            if let Some(ref bp) = backup_path
                && let Err(restore_err) = fs::rename(bp, &self.path)
            {
                return Err(StorageError::Io(format!(
                    "{save_err}; also failed to restore backup from {}: {restore_err}",
                    bp.display()
                )));
            }
            return Err(save_err);
        }
        Ok(backup_path)
    }
}

/// Persisted state for a single open SQL query tab in a connection workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedQueryTab {
    pub title: String,
    pub sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_query_id: Option<SavedQueryId>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub saved_snapshot: String,
}

/// Persisted SQL query tabs for one database scope within a connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseWorkspaceState {
    #[serde(default)]
    pub query_tabs: Vec<PersistedQueryTab>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_query_index: Option<usize>,
}

impl DatabaseWorkspaceState {
    pub fn is_empty(&self) -> bool {
        self.query_tabs.is_empty()
    }
}

/// Persisted per-connection workspace state (open SQL query tabs, never results).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionWorkspaceState {
    #[serde(default = "default_workspace_state_version")]
    pub version: u32,
    #[serde(default)]
    pub databases: BTreeMap<String, DatabaseWorkspaceState>,
}

const fn default_workspace_state_version() -> u32 {
    WORKSPACE_STATE_SCHEMA_VERSION
}

impl Default for ConnectionWorkspaceState {
    fn default() -> Self {
        Self {
            version: WORKSPACE_STATE_SCHEMA_VERSION,
            databases: BTreeMap::new(),
        }
    }
}

impl ConnectionWorkspaceState {
    pub fn is_empty(&self) -> bool {
        self.databases.values().all(DatabaseWorkspaceState::is_empty)
    }

    pub fn database(&self, scope: &str) -> Option<&DatabaseWorkspaceState> {
        self.databases.get(scope).filter(|s| !s.is_empty())
    }

    pub fn set_database(&mut self, scope: String, state: DatabaseWorkspaceState) -> bool {
        if state.is_empty() {
            self.databases.remove(&scope).is_some()
        } else if self.databases.get(&scope) == Some(&state) {
            false
        } else {
            self.databases.insert(scope, state);
            true
        }
    }
}

/// Atomic per-connection JSON persistence for open SQL query tabs.
#[derive(Clone, Debug)]
pub struct WorkspaceStateStore {
    dir: PathBuf,
}

impl WorkspaceStateStore {
    /// Resolves the default platform workspace state directory (`workspaces` under `data_local_dir`).
    pub fn default_dir() -> Result<PathBuf, StorageError> {
        Ok(data_local_dir().ok_or(StorageError::NoDataDir)?.join("workspaces"))
    }

    /// Opens a store backed by the given directory (used for custom paths and isolated tests).
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Opens the default platform workspace state store.
    pub fn open_default() -> Result<Self, StorageError> {
        Ok(Self::at(Self::default_dir()?))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, connection_id: ConnectionId) -> PathBuf {
        self.dir.join(format!("{connection_id}.json"))
    }

    /// Loads saved workspace state for `connection_id`, returning defaults if missing.
    pub fn load(&self, connection_id: ConnectionId) -> Result<ConnectionWorkspaceState, StorageError> {
        let path = self.path_for(connection_id);
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let mut state: ConnectionWorkspaceState =
                    serde_json::from_str(&raw).map_err(|e| StorageError::Parse(e.to_string()))?;
                state.databases.retain(|_, db| !db.is_empty());
                Ok(state)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                check_missing_or_dangling_symlink(&path, "workspace state file")?;
                Ok(ConnectionWorkspaceState::default())
            }
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }

    /// Atomically saves workspace state for `connection_id`, removing the file when empty.
    pub fn save(&self, connection_id: ConnectionId, state: &ConnectionWorkspaceState) -> Result<(), StorageError> {
        if state.is_empty() {
            self.delete(connection_id)
        } else {
            atomic_write_json(&self.path_for(connection_id), state)
        }
    }

    /// Removes the persisted workspace state file for `connection_id` if present.
    pub fn delete(&self, connection_id: ConnectionId) -> Result<(), StorageError> {
        match fs::remove_file(self.path_for(connection_id)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StorageError::Io(err.to_string())),
        }
    }
}

fn check_missing_or_dangling_symlink(path: &Path, label: &str) -> Result<(), StorageError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(StorageError::Io(format!(
            "{label} {} is a dangling symbolic link",
            path.display()
        ))),
        Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
            if path_or_ancestor_is_dangling_symlink(path) {
                Err(StorageError::Io(format!(
                    "{label} {} traverses a dangling symbolic link",
                    path.display()
                )))
            } else {
                Ok(())
            }
        }
        Err(meta_err) => Err(StorageError::Io(meta_err.to_string())),
    }
}

fn path_or_ancestor_is_dangling_symlink(path: &Path) -> bool {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(ancestor)
            && meta.file_type().is_symlink()
            && fs::metadata(ancestor).is_err()
        {
            return true;
        }
    }
    false
}

fn resolve_atomic_write_target(path: &Path) -> std::io::Result<PathBuf> {
    const MAX_SYMLINK_HOPS: usize = 40;
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link_target = fs::read_link(&current)?;
                current = if link_target.is_absolute() {
                    link_target
                } else {
                    match current.parent() {
                        Some(parent) if !parent.as_os_str().is_empty() => parent.join(link_target),
                        _ => Path::new(".").join(link_target),
                    }
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("too many levels of symbolic links while resolving {}", path.display()),
    ))
}

/// Atomically writes `bytes` to `path` (following symlinks) via a unique same-directory temporary file,
/// `sync_all`, metadata/ACL preservation, and rename.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let target = resolve_atomic_write_target(path)?;
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;
    let existing_meta = match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_file() => Some(meta),
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                format!("cannot atomically write to directory {}", target.display()),
            ));
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("cannot atomically replace non-regular file {}", target.display()),
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    if existing_meta.is_some() {
        require_target_write_permission(&target)?;
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".tablebricks-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if let Some(dest_meta) = existing_meta {
        #[cfg(unix)]
        {
            let tmp_meta = tmp.as_file().metadata()?;
            let owner = (dest_meta.uid() != tmp_meta.uid()).then(|| rustix::fs::Uid::from_raw(dest_meta.uid()));
            let group = (dest_meta.gid() != tmp_meta.gid()).then(|| rustix::fs::Gid::from_raw(dest_meta.gid()));
            if owner.is_some() || group.is_some() {
                rustix::fs::fchown(tmp.as_file(), owner, group)
                    .map_err(|err| std::io::Error::from_raw_os_error(err.raw_os_error()))?;
            }
        }
        tmp.as_file().set_permissions(dest_meta.permissions())?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        preserve_xattrs(&target, tmp.as_file())?;
        #[cfg(target_os = "macos")]
        preserve_macos_acl(&target, tmp.path())?;
    }
    if let Err(persist_err) = tmp.persist(&target) {
        #[cfg(target_os = "macos")]
        clear_macos_acl_best_effort(persist_err.file.path());
        return Err(persist_err.error);
    }
    Ok(())
}

fn require_target_write_permission(target: &Path) -> std::io::Result<()> {
    drop(fs::OpenOptions::new().write(true).open(target)?);
    Ok(())
}

#[cfg(target_os = "macos")]
fn is_missing_xattr(err: rustix::io::Errno) -> bool {
    matches!(err, rustix::io::Errno::NOENT | rustix::io::Errno::NOATTR)
}

#[cfg(target_os = "linux")]
fn is_missing_xattr(err: rustix::io::Errno) -> bool {
    matches!(err, rustix::io::Errno::NOENT | rustix::io::Errno::NODATA)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn list_xattr_names(path: &Path) -> std::io::Result<Vec<u8>> {
    for _ in 0..4 {
        let size = match rustix::fs::listxattr_query(path) {
            Ok(size) => size,
            Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS | rustix::io::Errno::NOENT) => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(std::io::Error::from_raw_os_error(err.raw_os_error())),
        };
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; size];
        match rustix::fs::listxattr(path, &mut *buf) {
            Ok(len) => {
                buf.truncate(len);
                return Ok(buf);
            }
            Err(rustix::io::Errno::RANGE) => continue,
            Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS | rustix::io::Errno::NOENT) => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(std::io::Error::from_raw_os_error(err.raw_os_error())),
        }
    }
    Err(std::io::Error::from_raw_os_error(
        rustix::io::Errno::RANGE.raw_os_error(),
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_xattr_value(path: &Path, name: &std::ffi::CStr) -> std::io::Result<Option<Vec<u8>>> {
    for _ in 0..4 {
        let size = match rustix::fs::getxattr_query(path, name) {
            Ok(size) => size,
            Err(err) if is_missing_xattr(err) => return Ok(None),
            Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS) => return Ok(None),
            Err(err) => return Err(std::io::Error::from_raw_os_error(err.raw_os_error())),
        };
        if size == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut val = vec![0u8; size];
        match rustix::fs::getxattr(path, name, &mut *val) {
            Ok(len) => {
                val.truncate(len);
                return Ok(Some(val));
            }
            Err(rustix::io::Errno::RANGE) => continue,
            Err(err) if is_missing_xattr(err) => return Ok(None),
            Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS) => return Ok(None),
            Err(err) => return Err(std::io::Error::from_raw_os_error(err.raw_os_error())),
        }
    }
    Err(std::io::Error::from_raw_os_error(
        rustix::io::Errno::RANGE.raw_os_error(),
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn preserve_xattrs(src: &Path, dst_file: &std::fs::File) -> std::io::Result<()> {
    let names = list_xattr_names(src)?;
    for raw_name in names.split(|&b| b == 0) {
        if raw_name.is_empty() {
            continue;
        }
        #[cfg(target_os = "macos")]
        if raw_name == b"com.apple.provenance" || raw_name == b"com.apple.macl" {
            continue;
        }
        let Ok(c_name) = std::ffi::CString::new(raw_name) else {
            continue;
        };
        let Some(value) = read_xattr_value(src, &c_name)? else {
            continue;
        };
        if let Err(err) =
            rustix::fs::fsetxattr(dst_file, &c_name, &value, rustix::fs::XattrFlags::empty())
            && !matches!(err, rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS)
        {
            return Err(std::io::Error::from_raw_os_error(err.raw_os_error()));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clear_macos_acl_best_effort(path: &Path) {
    drop(exacl::setfacl(&[path], &[], None));
}

#[cfg(target_os = "macos")]
fn preserve_macos_acl(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_acls = exacl::getfacl(src, None)?;
    let dst_acls = exacl::getfacl(dst, None)?;
    if src_acls == dst_acls {
        return Ok(());
    }
    exacl::setfacl(&[dst], &src_acls, None)
}

fn atomic_write_json<T: Serialize>(path: &Path, data: &T) -> Result<(), StorageError> {
    let encoded = serde_json::to_vec_pretty(data).map_err(|e| StorageError::Serialize(e.to_string()))?;
    atomic_write_bytes(path, &encoded).map_err(|e| StorageError::Io(e.to_string()))
}

/// Errors produced when loading or persisting connection storage.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum StorageError {
    #[error("unable to locate platform configuration directory")]
    NoConfigDir,
    #[error("unable to locate platform data directory")]
    NoDataDir,
    #[error("failed to read or write connections file: {0}")]
    Io(String),
    #[error("failed to parse connections file: {0}")]
    Parse(String),
    #[error("failed to serialize connections data: {0}")]
    Serialize(String),
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn platform_dirs_match_bundle_id_convention() {
        let cfg = config_dir().expect("config_dir");
        let data = data_local_dir().expect("data_local_dir");
        #[cfg(target_os = "macos")]
        {
            let suffix = Path::new("Library/Application Support/com.rselbach.tablebricks");
            assert!(cfg.ends_with(suffix), "unexpected macOS config_dir: {}", cfg.display());
            assert!(data.ends_with(suffix), "unexpected macOS data_local_dir: {}", data.display());
        }
        #[cfg(target_os = "linux")]
        {
            assert!(cfg.ends_with("tablebricks"), "unexpected Linux config_dir: {}", cfg.display());
            assert!(data.ends_with("tablebricks"), "unexpected Linux data_local_dir: {}", data.display());
        }
    }

    #[test]
    fn migrate_legacy_dir_moves_full_directory_when_target_missing() {
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join("dev.tablebricks.TableBricks");
        let target = root.path().join("nested/com.rselbach.tablebricks");
        fs::create_dir_all(legacy.join("updates")).expect("create legacy updates");
        fs::write(legacy.join("connections.json"), b"{}").expect("write connections");
        fs::write(legacy.join("settings.json"), b"{}").expect("write settings");
        fs::write(legacy.join("history.db"), b"sqlite-main").expect("write db");
        fs::write(legacy.join("history.db-wal"), b"sqlite-wal").expect("write wal");
        fs::write(legacy.join("history.db-shm"), b"sqlite-shm").expect("write shm");
        fs::write(legacy.join("updates/updater.json"), b"{}").expect("write updater");

        migrate_legacy_dir(&legacy, &target);

        assert!(!legacy.exists(), "legacy directory should be moved away");
        assert!(target.join("connections.json").is_file());
        assert!(target.join("settings.json").is_file());
        assert_eq!(fs::read(target.join("history.db")).expect("db"), b"sqlite-main");
        assert_eq!(fs::read(target.join("history.db-wal")).expect("wal"), b"sqlite-wal");
        assert_eq!(fs::read(target.join("history.db-shm")).expect("shm"), b"sqlite-shm");
        assert!(target.join("updates/updater.json").is_file());
    }

    #[test]
    fn migrate_legacy_dir_merges_without_overwriting_existing_files_or_splitting_wal() {
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join("dev.tablebricks.TableBricks");
        let target = root.path().join("com.rselbach.tablebricks");
        fs::create_dir_all(legacy.join("updates")).expect("create legacy updates");
        fs::create_dir_all(&target).expect("create target");

        fs::write(legacy.join("settings.json"), b"old-settings").expect("write legacy settings");
        fs::write(legacy.join("connections.json"), b"legacy-connections").expect("write legacy connections");
        fs::write(legacy.join("updates/updater.json"), b"legacy-updater").expect("write legacy updater");
        fs::write(legacy.join("history.db-wal"), b"old-wal").expect("write orphan wal");
        fs::write(legacy.join("history.db-shm"), b"old-shm").expect("write orphan shm");

        fs::write(target.join("settings.json"), b"new-settings").expect("write target settings");
        fs::write(target.join("history.db"), b"new-db").expect("write target db");

        migrate_legacy_dir(&legacy, &target);

        assert_eq!(
            fs::read(target.join("settings.json")).expect("read target settings"),
            b"new-settings"
        );
        assert_eq!(
            fs::read(target.join("connections.json")).expect("read migrated connections"),
            b"legacy-connections"
        );
        assert_eq!(
            fs::read(target.join("updates/updater.json")).expect("read migrated updater"),
            b"legacy-updater"
        );
        assert!(
            legacy.join("settings.json").is_file(),
            "conflicting legacy file should remain untouched"
        );
        assert!(!target.join("history.db-wal").exists(), "legacy WAL must not attach to target db");
        assert!(!target.join("history.db-shm").exists(), "legacy SHM must not attach to target db");
        assert!(legacy.join("history.db-wal").is_file());
        assert!(legacy.join("history.db-shm").is_file());

        let legacy2 = root.path().join("legacy2");
        let target2 = root.path().join("target2");
        fs::create_dir_all(&legacy2).expect("legacy2");
        fs::create_dir_all(&target2).expect("target2");
        fs::write(legacy2.join("history.db"), b"old-db").expect("old-db");
        fs::write(legacy2.join("history.db-wal"), b"old-wal").expect("old-wal");
        fs::write(legacy2.join("history.db-shm"), b"old-shm").expect("old-shm");
        fs::write(target2.join("history.db"), b"new-db").expect("new-db");

        migrate_legacy_dir(&legacy2, &target2);

        assert_eq!(fs::read(target2.join("history.db")).expect("target2 db"), b"new-db");
        assert!(!target2.join("history.db-wal").exists());
        assert!(!target2.join("history.db-shm").exists());
        assert!(legacy2.join("history.db").is_file());
        assert!(legacy2.join("history.db-wal").is_file());
        assert!(legacy2.join("history.db-shm").is_file());

        let legacy3 = root.path().join("legacy3");
        let target3 = root.path().join("target3");
        fs::create_dir_all(&legacy3).expect("legacy3");
        fs::create_dir_all(&target3).expect("target3");
        fs::write(legacy3.join("history.db"), b"db3").expect("db3");
        fs::write(legacy3.join("history.db-wal"), b"wal3").expect("wal3");
        fs::write(legacy3.join("history.db-shm"), b"shm3").expect("shm3");

        migrate_legacy_dir(&legacy3, &target3);

        assert_eq!(fs::read(target3.join("history.db")).expect("target3 db"), b"db3");
        assert_eq!(fs::read(target3.join("history.db-wal")).expect("target3 wal"), b"wal3");
        assert_eq!(fs::read(target3.join("history.db-shm")).expect("target3 shm"), b"shm3");
        assert!(!legacy3.exists());
    }

    #[cfg(unix)]
    #[test]
    fn migrate_legacy_dir_handles_symlinks_safely() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("tempdir");
        let external = root.path().join("dotfiles-config");
        fs::create_dir_all(&external).expect("create external");
        fs::write(external.join("settings.json"), b"external").expect("write external settings");

        let legacy_absent = root.path().join("legacy-symlink-absent");
        let target_absent = root.path().join("target-symlink-absent");
        symlink(&external, &legacy_absent).expect("create symlink");
        migrate_legacy_dir(&legacy_absent, &target_absent);

        assert!(!path_exists_or_symlink(&legacy_absent));
        assert!(
            fs::symlink_metadata(&target_absent)
                .expect("target symlink meta")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read(target_absent.join("settings.json")).expect("read through symlink"),
            b"external"
        );

        let legacy_present = root.path().join("legacy-symlink-present");
        let target_present = root.path().join("target-symlink-present");
        fs::create_dir_all(&target_present).expect("create target_present");
        symlink(&external, &legacy_present).expect("create second symlink");
        migrate_legacy_dir(&legacy_present, &target_present);

        assert!(path_exists_or_symlink(&legacy_present));
        assert!(external.join("settings.json").is_file());
        assert!(!target_present.join("settings.json").exists());
    }

    #[test]
    fn migrate_legacy_dir_noops_when_same_or_missing() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("same");
        fs::create_dir_all(&dir).expect("create dir");
        fs::write(dir.join("settings.json"), b"keep").expect("write settings");

        migrate_legacy_dir(&dir, &dir);
        assert_eq!(fs::read(dir.join("settings.json")).expect("read"), b"keep");

        let missing = root.path().join("missing");
        let target = root.path().join("unused-target");
        migrate_legacy_dir(&missing, &target);
        assert!(!target.exists());
    }

    #[test]
    fn settings_store_backup_and_save_preserves_corrupt_file() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("settings.json");
        let corrupt = b"{greendale broken";
        fs::write(&path, corrupt).expect("write corrupt settings");

        let store = SettingsStore::at(path.clone());
        let next = AppSettings {
            record_query_history: false,
            ..AppSettings::default()
        };
        let backup = store
            .backup_and_save(&next)
            .expect("backup_and_save")
            .expect("backup path");
        assert_eq!(fs::read(&backup).expect("read backup"), corrupt);
        assert_eq!(store.load().expect("reload settings"), next);

        let dir_path = root.path().join("settings-dir.json");
        fs::create_dir(&dir_path).expect("create settings directory");
        let dir_err = SettingsStore::at(dir_path.clone())
            .backup_and_save(&next)
            .expect_err("directory must not be backed up");
        assert!(matches!(dir_err, StorageError::Io(_)));
        assert!(dir_path.is_dir());
        assert!(
            !fs::read_dir(root.path())
                .expect("read root dir")
                .filter_map(Result::ok)
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("settings-dir.json.backup-")
                })
        );
    }
}
