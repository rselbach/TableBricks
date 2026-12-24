use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use chrono::Local;
use indexmap::IndexMap;
use rune::{
    ClipboardOffer, ColorScheme, FileDialogOptions, KeyEvent, PointerPress, PopupMenuRequest, QuitReason, QuitResponse,
    TextEdit, Tx,
};
use rune_kit::diff::{DiffMode, DiffState, FileDiff};
use rune_kit::shell::TabDragState;
use rune_kit::{MenuState, PaneState, SortDir, TableState};
use tb_core::{
    AccentColor, AppSettings, AppearancePreference, CellValue, ColumnMeta, ColumnSummary, ConnectionId,
    ConnectionProfile, ConnectionStore, ConnectionWorkspaceState, DatabaseInfo, DatabaseWorkspaceState, DbEngine,
    DbError, DbObject, DbObjectKind, DraftRowId, EnvTag, ExecutedSql, ExplainPlan, ExportFormat, FkLookupComponent,
    FkPeekRow, ForeignKeyRef, PageRequest, PasswordMode, PersistedQueryTab, QueryBatchResult, QueryEditTarget,
    QueryHistoryEntry, QueryStatementResult, RawCellValue, RequestId, SafetyDecision, SafetyPolicy, SavedQuery,
    SavedQueryId, SchemaInfo, SessionId, SettingsStore, SortOrder, SortSpec, SslMode, StagedCellValue, StagedChanges,
    StatementInspection, StorageError, StoreData, TabId, TablePage, TableStructure, TableTransactionSupport,
    ValidationError, WorkspaceStateStore, atomic_write_bytes, build_explain_sql_for_engine,
    build_fk_where_clause_for_engine, default_export_filename, evaluate_sql_safety_for_engine_with_session_mode,
    evaluate_staged_commit_safety, export_rows_for_engine, validate_row_editable, validate_row_editable_with_sources,
    validate_table_filter_where,
};
use tb_core::sql::{
    MysqlQuoteMode, PostgresSessionMode, SqlSessionMode, batch_sets_credentials_with_session_mode, cursor_line_col,
    format_sql, mysql_slice_has_multiple_statements, postgres_slice_has_multiple_statements,
    split_statements_for_engine_with_session_mode, statement_at_cursor_for_engine_with_session_mode,
    trim_sql_whitespace_for_engine,
};

use tb_update::{UpdateFailure, UpdateStatus};

use crate::update::{UpdateBridge, UpdateHostEvent, UpdateUiState, manual_check_notice};
use crate::worker::{LibraryDeletion, QUERY_HISTORY_LIMIT, WorkerBridge, WorkerCmd, WorkerEvent};

pub const STATUS_NOTICE_DURATION_SECS: f64 = 4.0;
pub const STATUS_NOTICE_ERROR_DURATION_SECS: f64 = 6.0;
pub const STATUS_NOTICE_LEAVE_GRACE_SECS: f64 = 1.5;
pub const WORKSPACE_AUTOSAVE_DEBOUNCE_SECS: f64 = 0.75;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum WorkspaceAutosaveTimer {
    #[default]
    Idle,
    Pending,
    Running { due: f64 },
}

pub const SESSION_RAIL_MIN_WIDTH: f32 = 72.0;
pub const SESSION_RAIL_DEFAULT_WIDTH: f32 = 160.0;
pub const SESSION_RAIL_MAX_WIDTH: f32 = 300.0;
pub const SESSION_RAIL_EXPANDED_THRESHOLD: f32 = 118.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StatusNoticeTimer {
    Pending { duration: f64 },
    Running { due: f64 },
    Paused { remaining: f64 },
    Pinned,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusNotice {
    pub message: String,
    pub is_error: bool,
    pub hovered: bool,
    pub timer: StatusNoticeTimer,
    pub reveal_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Launcher,
    Workspace(SessionId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarTab {
    #[default]
    Items,
    Queries,
    History,
}

impl SidebarTab {
    pub const ALL: [Self; 3] = [Self::Items, Self::Queries, Self::History];

    pub const fn index(self) -> usize {
        match self {
            Self::Items => 0,
            Self::Queries => 1,
            Self::History => 2,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Queries,
            2 => Self::History,
            _ => Self::Items,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnLoadState {
    Loading(RequestId),
    Loaded(Vec<ColumnSummary>),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct ConnectedData {
    pub server_version: String,
    pub mode_seq: u64,
    pub mysql_quote_mode: Option<MysqlQuoteMode>,
    pub mysql_grid_quote_mode: Option<MysqlQuoteMode>,
    pub postgres_session_mode: Option<PostgresSessionMode>,
    pub databases: Vec<DatabaseInfo>,
    pub active_database: Option<String>,
    pub schemas: Vec<SchemaInfo>,
    pub active_schema: Option<String>,
    pub objects: Vec<DbObject>,
    pub expanded_columns: HashMap<(String, String), ColumnLoadState>,
    pub selected_object: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub enum ConnectionState {
    Disconnected { reason: Option<String> },
    Connecting,
    Connected(Box<ConnectedData>),
    Reconnecting,
    Failed(String),
}

impl ConnectionState {
    pub fn as_connected(&self) -> Option<&ConnectedData> {
        match self {
            Self::Connected(data) => Some(data),
            _ => None,
        }
    }

    pub fn as_connected_mut(&mut self) -> Option<&mut ConnectedData> {
        match self {
            Self::Connected(data) => Some(data),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TestStatus {
    Idle,
    Testing(RequestId),
    Ok(String),
    Err(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenFormSelect {
    #[default]
    None,
    Env,
    Safety,
    PasswordMode,
    SslMode,
}

#[derive(Clone, Debug)]
pub struct ConnectionFormState {
    pub editing_id: Option<ConnectionId>,
    pub engine: DbEngine,
    pub name: TextEdit,
    pub folder: TextEdit,
    pub host: TextEdit,
    pub port: TextEdit,
    pub user: TextEdit,
    pub password: TextEdit,
    pub database: TextEdit,
    pub file_path: TextEdit,
    pub ca_cert: TextEdit,
    pub cert: TextEdit,
    pub key: TextEdit,
    pub env: EnvTag,
    pub color: AccentColor,
    pub safety: SafetyPolicy,
    pub password_mode: PasswordMode,
    pub ssl_mode: SslMode,
    pub open_select: OpenFormSelect,
    pub test_status: TestStatus,
    pub validation_error: Option<String>,
    pub(crate) field_error: Option<(&'static str, &'static str)>,
    pub loading_credential: bool,
    pub password_touched: bool,
    pub saving_req_id: Option<RequestId>,
}

impl ConnectionFormState {
    pub fn new_blank() -> Self {
        Self {
            editing_id: None,
            engine: DbEngine::Postgres,
            name: TextEdit::new(""),
            folder: TextEdit::new(""),
            host: TextEdit::new("127.0.0.1"),
            port: TextEdit::new("5432"),
            user: TextEdit::new("postgres"),
            password: TextEdit::new(""),
            database: TextEdit::new(""),
            file_path: TextEdit::new(""),
            ca_cert: TextEdit::new(""),
            cert: TextEdit::new(""),
            key: TextEdit::new(""),
            env: EnvTag::Local,
            color: AccentColor::Green,
            safety: SafetyPolicy::Unrestricted,
            password_mode: PasswordMode::Keychain,
            ssl_mode: SslMode::Prefer,
            open_select: OpenFormSelect::None,
            test_status: TestStatus::Idle,
            validation_error: None,
            field_error: None,
            loading_credential: false,
            password_touched: false,
            saving_req_id: None,
        }
    }

    pub fn set_engine(&mut self, engine: DbEngine) {
        if self.editing_id.is_some() || self.engine == engine {
            return;
        }
        self.engine = engine;
        if engine != DbEngine::Sqlite {
            let port_trimmed = self.port.text.trim();
            if port_trimmed.is_empty() || matches!(port_trimmed, "0" | "5432" | "3306") {
                self.port = TextEdit::new(engine.default_port().to_string());
            }
            let user_trimmed = self.user.text.trim();
            if user_trimmed.is_empty() || matches!(user_trimmed, "postgres" | "root") {
                self.user = TextEdit::new(engine.default_user());
            }
        }
        self.open_select = OpenFormSelect::None;
        self.validation_error = None;
        self.field_error = None;
        self.test_status = TestStatus::Idle;
    }

    pub fn from_profile(profile: &ConnectionProfile, loading_credential: bool) -> Self {
        Self {
            editing_id: Some(profile.id),
            engine: profile.engine,
            name: TextEdit::new(&profile.name),
            folder: TextEdit::new(profile.folder.as_deref().unwrap_or("")),
            host: TextEdit::new(&profile.host),
            port: if profile.engine == DbEngine::Sqlite {
                TextEdit::new("")
            } else {
                TextEdit::new(profile.port.to_string())
            },
            user: TextEdit::new(&profile.user),
            password: TextEdit::new(""),
            database: TextEdit::new(profile.database.as_deref().unwrap_or("")),
            file_path: TextEdit::new(
                profile
                    .file_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            ca_cert: TextEdit::new(
                profile
                    .ssl
                    .ca_cert_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            cert: TextEdit::new(
                profile
                    .ssl
                    .client_cert_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            key: TextEdit::new(
                profile
                    .ssl
                    .client_key_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            env: profile.env,
            color: profile.color,
            safety: profile.safety,
            password_mode: profile.password_mode,
            ssl_mode: profile.ssl.mode,
            open_select: OpenFormSelect::None,
            test_status: TestStatus::Idle,
            validation_error: None,
            field_error: None,
            loading_credential,
            password_touched: false,
            saving_req_id: None,
        }
    }

    fn test_password_override(&self) -> Option<String> {
        // An explicit empty password prevents the worker from rereading a cleared secret.
        (self.engine != DbEngine::Sqlite && self.password_mode == PasswordMode::Keychain
            && (self.password_touched || !self.password.text.is_empty()))
            .then(|| self.password.text.clone())
    }

    fn validated_profile(&mut self, existing: Option<&ConnectionProfile>, tx: &mut Tx) -> Option<ConnectionProfile> {
        self.field_error = None;
        let error = match self.to_profile(existing) {
            Ok(profile) => return Some(profile),
            Err(error) => error,
        };
        let (field, message) = match error {
            ValidationError::EmptyField(_) if self.engine == DbEngine::Sqlite =>
                ("form-sqlite-path", "Choose a database file or enter :memory:."),
            ValidationError::EmptyField("host" | "name") => ("form-host", "Enter a host or socket path."),
            ValidationError::EmptyField(_) => ("form-user", "Enter a user name."),
            ValidationError::InvalidPort => ("form-port", "Use 1–65535."),
            ValidationError::IncompleteClientCert if self.cert.text.trim().is_empty() =>
                ("form-cert", "Add the matching client certificate."),
            ValidationError::IncompleteClientCert => ("form-key", "Add the matching client key."),
            ValidationError::MissingFile("CA certificate", _) => ("form-ca-cert", "CA certificate not found."),
            ValidationError::MissingFile("client certificate", _) => ("form-cert", "Client certificate not found."),
            ValidationError::MissingFile(_, _) => ("form-key", "Client key not found."),
        };
        self.test_status = TestStatus::Idle;
        self.field_error = Some((field, message));
        tx.focus_when_shown_in(field, "input", true);
        tx.scroll_center(field);
        None
    }

    fn to_profile(&self, existing: Option<&ConnectionProfile>) -> Result<ConnectionProfile, ValidationError> {
        let created_at = existing.map(|p| p.created_at).unwrap_or_else(chrono::Utc::now);
        let last_connected_at = existing.and_then(|p| p.last_connected_at);

        let mut profile = if self.engine == DbEngine::Sqlite {
            let file_path = non_empty_opt(&self.file_path.text).map(PathBuf::from);
            let mut name = self.name.text.trim().to_owned();
            if name.is_empty()
                && let Some(ref fp) = file_path
            {
                let path_str = fp.to_string_lossy();
                if path_str == ":memory:" {
                    name = "SQLite (memory)".to_owned();
                } else if let Some(stem) = fp.file_stem().and_then(|s| s.to_str())
                    && !stem.trim().is_empty()
                {
                    name = stem.to_owned();
                } else {
                    name = path_str.into_owned();
                }
            }
            ConnectionProfile {
                id: self.editing_id.unwrap_or_default(),
                name,
                engine: DbEngine::Sqlite,
                folder: non_empty_opt(&self.folder.text),
                env: self.env,
                color: self.color,
                safety: self.safety,
                host: String::new(),
                port: 0,
                user: String::new(),
                password_mode: PasswordMode::None,
                database: None,
                file_path,
                ssl: tb_core::SslConfig {
                    mode: SslMode::Disable,
                    ..Default::default()
                },
                created_at,
                last_connected_at,
            }
        } else {
            let host = self.host.text.trim();
            let port = if host.starts_with('/') && self.port.text.trim().is_empty() {
                self.engine.default_port()
            } else {
                self.port
                    .text
                    .trim()
                    .parse::<u16>()
                    .map_err(|_| ValidationError::InvalidPort)?
            };
            ConnectionProfile {
                id: self.editing_id.unwrap_or_default(),
                name: self.name.text.trim().to_owned(),
                engine: self.engine,
                folder: non_empty_opt(&self.folder.text),
                env: self.env,
                color: self.color,
                safety: self.safety,
                host: host.to_owned(),
                port,
                user: self.user.text.trim().to_owned(),
                password_mode: self.password_mode,
                database: non_empty_opt(&self.database.text),
                file_path: None,
                ssl: tb_core::SslConfig {
                    mode: self.ssl_mode,
                    ca_cert_path: non_empty_opt(&self.ca_cert.text).map(Into::into),
                    client_cert_path: non_empty_opt(&self.cert.text).map(Into::into),
                    client_key_path: non_empty_opt(&self.key.text).map(Into::into),
                },
                created_at,
                last_connected_at,
            }
        };

        if profile.name.is_empty() && !profile.host.is_empty() {
            profile.name = profile.host.clone();
        }
        profile.validate()?;
        Ok(profile)
    }
}

fn non_empty_opt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    Database,
    Connection,
    QuickJump,
}

#[derive(Clone, Debug)]
pub struct PickerState {
    pub kind: PickerKind,
    pub query: TextEdit,
    pub highlighted: usize,
}

impl PickerState {
    pub fn new(kind: PickerKind) -> Self {
        Self {
            kind,
            query: TextEdit::new(""),
            highlighted: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImportUrlState {
    pub url: TextEdit,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PasswordPromptState {
    pub session_id: Option<SessionId>,
    pub connection_id: ConnectionId,
    pub connection_name: String,
    pub database_override: Option<String>,
    pub preferred_schema: Option<String>,
    pub apply_profile: bool,
    pub password: TextEdit,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SaveQueryModalState {
    pub session_id: SessionId,
    pub tab_id: TabId,
    pub editing_id: Option<SavedQueryId>,
    pub(crate) close: Option<CloseRequest>,
    pub(crate) sql: String,
    pub name: TextEdit,
    pub folder: TextEdit,
    pub scope_all_connections: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum PendingProtectedAction {
    ExecuteSql {
        statements: Vec<String>,
        executed_sql_text: String,
        row_limit: Option<usize>,
        approved_sql_mode: SqlSessionMode,
    },
    ExplainAnalyze {
        statement: String,
        approved_sql_mode: SqlSessionMode,
    },
    RefreshQueryResult {
        result_idx: usize,
        result_gen: u64,
        sql: String,
        row_limit: Option<usize>,
        approved_sql_mode: SqlSessionMode,
    },
}

#[derive(Clone, Debug)]
pub struct SafetyConfirmModalState {
    pub connection_name: String,
    pub database: Option<String>,
    pub session_id: SessionId,
    pub connect_req_id: RequestId,
    pub tab_id: TabId,
    pub policy: SafetyPolicy,
    pub env: EnvTag,
    pub reason: String,
    pub statements: Vec<StatementInspection>,
    pub is_destructive: bool,
    pub destructive_ack: bool,
    pub pending: PendingProtectedAction,
}

#[derive(Clone, Copy, Debug)]
pub enum ExportScope {
    Page { offset: i64 },
    Query { total_rows_seen: usize },
}

#[derive(Clone, Debug)]
pub struct ExportModalState {
    pub engine: DbEngine,
    pub source_label: String,
    pub scope: ExportScope,
    pub excludes_staged_edits: bool,
    pub schema: Option<String>,
    pub table_name: TextEdit,
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<CellValue>>,
    pub format: ExportFormat,
    pub exporting_req: Option<RequestId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedDiscard {
    session_id: SessionId,
    tab_id: TabId,
    result: Option<(u64, usize)>,
    staged_gen: u64,
    pub(crate) count: usize,
    pub(crate) source: String,
}

#[derive(Clone, Debug, Default)]
pub enum OverlayState {
    #[default]
    None,
    ConnectionForm(Box<ConnectionFormState>),
    ImportUrl(ImportUrlState),
    Picker(PickerState),
    PasswordPrompt(PasswordPromptState),
    SaveQuery(Box<SaveQueryModalState>),
    SafetyConfirm(Box<SafetyConfirmModalState>),
    Export(Box<ExportModalState>),
    DeleteConfirm(ConnectionId),
    DeleteFromLibrary { target: LibraryDeletion, prompt: String, pending: bool },
    DiscardStaged(StagedDiscard),
    Settings,
    About,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingMenuKey {
    pub event: KeyEvent,
    pub queued_at: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuBarState {
    pub open_menu: Option<usize>,
    pub open_submenu: Option<&'static str>,
    pub restore_focus: Option<String>,
    pub pending_key: Option<PendingMenuKey>,
}

impl MenuBarState {
    pub fn close(&mut self) {
        self.open_menu = None;
        self.open_submenu = None;
    }

    pub fn open(&mut self, index: usize, tx: &Tx) {
        if self.open_menu.is_none() {
            self.restore_focus = tx.focused().map(str::to_owned);
        }
        self.open_menu = Some(index);
        self.open_submenu = None;
    }

    pub fn close_and_restore_focus(&mut self, tx: &mut Tx) {
        self.close();
        if let Some(key) = self.restore_focus.take() {
            tx.focus(key, false);
        }
    }

    pub fn queue_edit_key(&mut self, event: KeyEvent, tx: &mut Tx) {
        self.close();
        if let Some(key) = self.restore_focus.take() {
            tx.focus(key, false);
            self.pending_key = Some(PendingMenuKey { event, queued_at: None });
            tx.wake_after(Duration::ZERO);
        } else {
            tx.send_key(event);
        }
    }
}

pub(crate) const WORKSPACE_MAIN_MIN_WIDTH: f32 = 400.0;
pub const CONSOLE_DEFAULT_HEIGHT: f32 = 184.0;
pub const CONSOLE_MIN_HEIGHT: f32 = 96.0;
pub const CONSOLE_MIN_STAGE_HEIGHT: f32 = 320.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleLogEntry {
    pub timestamp: String,
    pub sql: String,
    pub duration_ms: u64,
    pub error: Option<String>,
}

impl ConsoleLogEntry {
    pub fn from_executed(exec: ExecutedSql) -> Self {
        Self {
            timestamp: Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            sql: exec.sql,
            duration_ms: exec.duration_ms,
            error: exec.error,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableViewMode {
    #[default]
    Data,
    Structure,
    Indexes,
}

impl TableViewMode {
    pub const fn index(self) -> usize {
        match self {
            Self::Data => 0,
            Self::Structure => 1,
            Self::Indexes => 2,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Structure,
            2 => Self::Indexes,
            _ => Self::Data,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Existing(usize),
    Draft(DraftRowId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GridSelection {
    #[default]
    None,
    Row(RowKey),
    Cell(RowKey, usize),
}

impl GridSelection {
    pub fn row(self) -> Option<RowKey> {
        match self {
            Self::None => None,
            Self::Row(row) | Self::Cell(row, _) => Some(row),
        }
    }

    pub fn column_for(self, row: RowKey) -> Option<usize> {
        match self {
            Self::Cell(selected, col) if selected == row => Some(col),
            _ => None,
        }
    }

    fn select_row(&mut self, row: RowKey) {
        if self.row() != Some(row) {
            *self = Self::Row(row);
        }
    }
}

impl RowKey {
    fn focus_editor(self, key: String, tx: &mut Tx) {
        tx.scroll_into_view_in(key.clone(), self.id_string());
        tx.scroll_into_view_in(key, "inline-editor-anchor");
        tx.focus_when_shown("inline-cell-editor", true);
    }

    fn id_string(self) -> String {
        match self {
            Self::Draft(id) => id.to_string(),
            Self::Existing(idx) => format!("r-{idx}"),
        }
    }
}

enum GridEdit {
    Set(usize, StagedCellValue),
    ToggleDelete,
}

impl GridEdit {
    fn apply(
        self,
        row: RowKey,
        staged: &mut StagedChanges,
        rows: &[Vec<CellValue>],
        raw_rows: &[Vec<RawCellValue>],
    ) -> bool {
        match row {
            RowKey::Draft(id) => match self {
                Self::ToggleDelete => staged.remove_insert_row(id),
                Self::Set(col, value) => {
                    let Some(prev) = staged.insert_row(id).and_then(|r| r.values.get(col)) else {
                        return false;
                    };
                    if prev == &value {
                        return false;
                    }
                    staged.stage_insert_cell_edit(id, col, value);
                    true
                }
            },
            RowKey::Existing(idx) => {
                let Some(original) = rows.get(idx) else { return false };
                let raw = raw_rows.get(idx).map(Vec::as_slice);
                match self {
                    Self::ToggleDelete => {
                        staged.toggle_delete_row_with_raw(idx, original, raw);
                    }
                    Self::Set(col, value) => {
                        let Some(cell) = original.get(col) else { return false };
                        let unchanged = match staged.effective_existing_cell(idx, col) {
                            Some(prev) => prev == &value,
                            None => value.matches_original(cell),
                        };
                        if unchanged {
                            return false;
                        }
                        staged.stage_cell_edit_with_raw(idx, original, raw, col, value);
                    }
                }
                true
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ActiveCellEdit {
    pub row_key: RowKey,
    pub col_idx: usize,
    pub edit: TextEdit,
    origin: EditOrigin,
}

#[derive(Clone, Copy, Debug)]
enum EditOrigin {
    Null,
    Default,
    Literal,
}

impl ActiveCellEdit {
    fn next_column(
        &self,
        len: usize,
        backward: bool,
        available: impl Fn(&usize) -> bool,
    ) -> Option<(RowKey, usize)> {
        let next = if backward {
            (0..self.col_idx).rev().find(available)
        } else {
            (self.col_idx + 1..len).find(available)
        };
        next.map(|col| (self.row_key, col))
    }

    fn value(&self) -> StagedCellValue {
        let text = &self.edit.text;
        match self.origin {
            EditOrigin::Null if text.is_empty() => StagedCellValue::Null,
            EditOrigin::Default if text.is_empty() || text == "DEFAULT" => StagedCellValue::DefaultExpr,
            _ => StagedCellValue::Literal(text.clone()),
        }
    }
}

pub trait GridRows {
    fn rows(&self) -> &[Vec<CellValue>];
    fn raw_row(&self, idx: usize) -> Option<&[RawCellValue]>;
    fn staged(&self) -> &StagedChanges;
    fn column(&self, idx: usize) -> Option<&ColumnMeta>;

    fn visual_row_count(&self) -> usize {
        self.staged().inserts.len() + self.rows().len()
    }

    fn visual_row_key(&self, visual_idx: usize) -> Option<RowKey> {
        let page_len = self.rows().len();
        if visual_idx < page_len {
            return Some(RowKey::Existing(visual_idx));
        }
        let draft_idx = visual_idx - page_len;
        self.staged().inserts.get(draft_idx).map(|d| RowKey::Draft(d.id))
    }

    fn row_id_string(&self, visual_idx: usize) -> String {
        match self.visual_row_key(visual_idx) {
            Some(row) => row.id_string(),
            None => format!("r-missing-{visual_idx}"),
        }
    }

    fn row_key_to_visual_idx(&self, row_key: RowKey) -> Option<usize> {
        let page_len = self.rows().len();
        match row_key {
            RowKey::Existing(idx) => (idx < page_len).then_some(idx),
            RowKey::Draft(id) => self
                .staged()
                .inserts
                .iter()
                .position(|d| d.id == id)
                .map(|i| page_len + i),
        }
    }

    fn staged_cell(&self, row: RowKey, col: usize) -> Option<&StagedCellValue> {
        match row {
            RowKey::Draft(id) => self.staged().insert_row(id)?.values.get(col),
            RowKey::Existing(idx) => self.staged().effective_existing_cell(idx, col),
        }
    }

    fn effective_cell(&self, row: RowKey, col: usize) -> CellValue {
        let Some(meta) = self.column(col) else {
            return CellValue::Null;
        };
        if let Some(value) = self.staged_cell(row, col) {
            return value.to_preview_cell(meta);
        }
        match row {
            RowKey::Existing(idx) => self
                .rows()
                .get(idx)
                .and_then(|r| r.get(col))
                .cloned()
                .unwrap_or(CellValue::Null),
            RowKey::Draft(_) => CellValue::Null,
        }
    }

    fn effective_raw_cell(&self, row: RowKey, col: usize) -> Option<RawCellValue> {
        let RowKey::Existing(idx) = row else { return None };
        if self.staged_cell(row, col).is_some() {
            return None;
        }
        self.raw_row(idx)?.get(col).cloned()
    }

    fn cell_editor(&self, row_key: RowKey, col_idx: usize) -> Option<ActiveCellEdit> {
        let (text, origin) = match self.staged_cell(row_key, col_idx) {
            Some(StagedCellValue::Literal(text)) => (text.clone(), EditOrigin::Literal),
            Some(StagedCellValue::DefaultExpr) => ("DEFAULT".to_owned(), EditOrigin::Default),
            Some(StagedCellValue::Null) => (String::new(), EditOrigin::Null),
            None => {
                let RowKey::Existing(idx) = row_key else { return None };
                let value = self.rows().get(idx)?.get(col_idx)?;
                let origin = if value.is_null() {
                    EditOrigin::Null
                } else {
                    EditOrigin::Literal
                };
                (value.to_edit_string(), origin)
            }
        };
        let mut edit = TextEdit::new(&text);
        edit.set_selection(0, text.len());
        Some(ActiveCellEdit { row_key, col_idx, edit, origin })
    }
}

impl GridRows for TableTabState {
    fn rows(&self) -> &[Vec<CellValue>] {
        self.page.as_ref().map_or(&[], |p| p.rows.as_slice())
    }

    fn raw_row(&self, idx: usize) -> Option<&[RawCellValue]> {
        self.page.as_ref()?.raw_row(idx)
    }

    fn staged(&self) -> &StagedChanges {
        &self.staged
    }

    fn column(&self, idx: usize) -> Option<&ColumnMeta> {
        self.columns()?.get(idx)
    }
}

impl GridRows for QueryResultTabState {
    fn rows(&self) -> &[Vec<CellValue>] {
        &self.statement.rows
    }

    fn raw_row(&self, idx: usize) -> Option<&[RawCellValue]> {
        self.statement.raw_row(idx)
    }

    fn staged(&self) -> &StagedChanges {
        &self.staged
    }

    fn column(&self, idx: usize) -> Option<&ColumnMeta> {
        self.edit_target()
            .and_then(|t| t.source_column(idx))
            .or_else(|| self.statement.columns.get(idx))
    }
}

#[derive(Clone, Debug)]
pub struct FkPeekState {
    pub anchor_key: String,
    pub fk: ForeignKeyRef,
    pub components: Vec<FkLookupComponent>,
    pub choices: Vec<(ForeignKeyRef, Vec<FkLookupComponent>)>,
    pub req_id: Option<RequestId>,
    pub loading: bool,
    pub result: Option<FkPeekRow>,
    pub error: Option<String>,
}

pub enum FilterError {
    Details(String),
    Dismissed,
}

pub struct TableTabState {
    pub engine: DbEngine,
    pub schema: String,
    pub object_name: String,
    pub object_kind: DbObjectKind,
    pub view_mode: TableViewMode,
    pub filter_input: TextEdit,
    pub applied_filter: Option<String>,
    pub filter_error: Option<FilterError>,
    // Kept until these rows are displayed, including responses deferred by staged edits.
    requested_page: Option<PageRequest>,
    pub sort: Option<SortSpec>,
    pub page_size: i64,
    pub page_size_open: bool,
    pub offset: i64,
    pub page_loading: bool,
    pub structure_loading: bool,
    pub latest_page_req: Option<RequestId>,
    pub latest_structure_req: Option<RequestId>,
    pub page: Option<TablePage>,
    pub pending_page: Option<TablePage>,
    pub page_error: Option<String>,
    pub reload_on_reconnect: bool,
    pub structure: Option<TableStructure>,
    pub structure_error: Option<String>,
    pub data_table: TableState,
    pub structure_table: TableState,
    pub indexes_table: TableState,
    pub selection: GridSelection,
    pub editing_cell: Option<ActiveCellEdit>,
    pub row_menu: Option<(RowKey, PointerPress)>,
    pub space_menu: Option<PointerPress>,
    pub staged: StagedChanges,
    pub staged_gen: u64,
    pub commit_staged_gen: Option<u64>,
    pub diff_drawer_open: bool,
    pub diff_state: DiffState,
    pub committing: bool,
    pub commit_req_id: Option<RequestId>,
    pub commit_error: Option<String>,
    pub fk_peek: Option<FkPeekState>,
    pub auto_select_first_row: bool,
    pub inspector_search: TextEdit,
    pub inspector_json_pretty: bool,
    pub header_menu: Option<(String, PointerPress)>,
    pub ddl_expanded: bool,
    pub tab_id: TabId,
}

impl TableTabState {
    pub fn new(
        tab_id: TabId,
        engine: DbEngine,
        schema: String,
        object_name: String,
        object_kind: DbObjectKind,
        page_req: Option<RequestId>,
        structure_req: Option<RequestId>,
    ) -> Self {
        let tid = tab_id.get();
        Self {
            engine,
            schema,
            object_name,
            object_kind,
            view_mode: TableViewMode::Data,
            filter_input: TextEdit::new(""),
            applied_filter: None,
            filter_error: None,
            requested_page: None,
            sort: None,
            page_size: 300,
            page_size_open: false,
            offset: 0,
            page_loading: page_req.is_some(),
            structure_loading: structure_req.is_some(),
            latest_page_req: page_req,
            latest_structure_req: structure_req,
            page: None,
            pending_page: None,
            page_error: None,
            reload_on_reconnect: false,
            structure: None,
            structure_error: None,
            data_table: TableState::new().key(format!("tb-data-{tid}")),
            structure_table: TableState::new().key(format!("tb-struct-{tid}")),
            indexes_table: TableState::new().key(format!("tb-idx-{tid}")),
            selection: GridSelection::None,
            editing_cell: None,
            row_menu: None,
            space_menu: None,
            staged: StagedChanges::new(),
            staged_gen: 0,
            commit_staged_gen: None,
            diff_drawer_open: false,
            diff_state: DiffState::default(),
            committing: false,
            commit_req_id: None,
            commit_error: None,
            fk_peek: None,
            auto_select_first_row: false,
            inspector_search: TextEdit::new(""),
            inspector_json_pretty: true,
            header_menu: None,
            ddl_expanded: true,
            tab_id,
        }
    }

    pub fn page_request(&self) -> PageRequest {
        PageRequest {
            schema: self.schema.clone(),
            table: self.object_name.clone(),
            filter_where: self.applied_filter.clone(),
            sort: self.sort.clone(),
            limit: self.page_size,
            offset: self.offset,
        }
    }

    fn sync_sort_header(&mut self) {
        if let Some(sort) = &self.sort {
            let dir = if sort.ascending { SortDir::Ascending } else { SortDir::Descending };
            self.data_table.set_sort(sort.column.clone(), dir);
        } else {
            self.data_table.clear_sort();
        }
    }

    pub(crate) fn filter_pending(&self) -> bool {
        self.requested_page.as_ref().is_some_and(|r| r.filter_where != self.applied_filter)
    }

    fn start_page(&mut self, req_id: Option<RequestId>, request: &PageRequest) {
        self.pending_page = None;
        self.page_error = None;
        self.requested_page = Some(request.clone());
        self.latest_page_req = req_id;
        self.page_loading = req_id.is_some();
        if req_id.is_none() {
            // Workerless scenes apply controls synchronously.
            self.accept_page_request();
        }
    }

    fn accept_page_request(&mut self) {
        if let Some(request) = self.requested_page.take() {
            self.applied_filter = request.filter_where;
            self.sort = request.sort;
            self.offset = request.offset;
            self.page_size = request.limit;
            self.sync_sort_header();
        }
    }

    fn clear_selection(&mut self) {
        self.selection = GridSelection::None;
        self.editing_cell = None;
        self.data_table.clear_selection();
    }

    fn clear_staged(&mut self) {
        self.staged.clear();
        self.mark_staged_mutated();
    }

    pub fn mark_staged_mutated(&mut self) {
        self.staged_gen = self.staged_gen.wrapping_add(1);
        if let Some(RowKey::Draft(id)) = self.selection.row()
            && self.staged.insert_row(id).is_none()
        {
            self.clear_selection();
        }
    }

    pub fn apply_page(&mut self, page: TablePage, clear_staged: bool) {
        let row_count = page.rows.len();
        let col_count = page.columns.len();
        let auto_select = self.auto_select_first_row;
        self.auto_select_first_row = false;
        self.accept_page_request();
        // The engine can move an out-of-range request back to the last page.
        self.offset = page.offset.max(0);
        self.page = Some(page);
        self.pending_page = None;
        self.page_error = None;
        self.reload_on_reconnect = false;
        if clear_staged {
            self.editing_cell = None;
            self.clear_staged();
            self.rebuild_diff_state();
        } else if self.editing_cell.as_ref().is_some_and(|e| e.col_idx >= col_count) {
            self.editing_cell = None;
        }
        if auto_select && row_count > 0 {
            self.selection = if col_count > 0 {
                GridSelection::Cell(RowKey::Existing(0), 0)
            } else {
                GridSelection::Row(RowKey::Existing(0))
            };
            self.data_table.select("r-0".to_owned());
        } else if let Some(RowKey::Existing(sel)) = self.selection.row()
            && sel >= row_count
        {
            self.clear_selection();
        } else if let GridSelection::Cell(row_key, col_idx) = self.selection
            && col_idx >= col_count
        {
            self.selection = GridSelection::Row(row_key);
        }
    }

    pub fn apply_pending_page_if_clean(&mut self) {
        if !self.committing
            && !self.staged.has_changes()
            && let Some(deferred) = self.pending_page.take()
        {
            self.apply_page(deferred, true);
        }
    }

    pub fn columns(&self) -> Option<&[ColumnMeta]> {
        self.page
            .as_ref()
            .map(|p| p.columns.as_slice())
            .or_else(|| self.structure.as_ref().map(|s| s.columns.as_slice()))
    }

    pub fn all_foreign_keys(&self) -> Vec<ForeignKeyRef> {
        if let Some(page) = &self.page {
            return page.all_foreign_keys().into_iter().cloned().collect();
        }
        if let Some(structure) = &self.structure {
            return structure.all_foreign_keys().into_iter().cloned().collect();
        }
        Vec::new()
    }

    pub fn resolve_fk_for_row(&self, fk: &ForeignKeyRef, row_key: RowKey) -> Option<Vec<FkLookupComponent>> {
        if !fk.is_resolvable() {
            return None;
        }
        let columns = self.columns()?;
        let mut components = Vec::with_capacity(fk.source_columns.len());
        for (src_col, dst_col) in fk.source_columns.iter().zip(fk.target_columns.iter()) {
            let col_idx = columns.iter().position(|c| c.name == *src_col)?;
            let val = self.effective_cell(row_key, col_idx);
            if val.is_null() {
                return None;
            }
            let raw_value = self.effective_raw_cell(row_key, col_idx);
            if raw_value.as_ref().is_some_and(RawCellValue::is_null) {
                return None;
            }
            components.push(FkLookupComponent {
                target_column: dst_col.clone(),
                source_col: columns[col_idx].clone(),
                value: val,
                raw_value,
            });
        }
        Some(components)
    }

    pub fn transaction_support(&self) -> TableTransactionSupport {
        if self.engine != DbEngine::Mysql {
            return TableTransactionSupport::Supported;
        }
        if let Some(page) = &self.page
            && page.transaction_support != TableTransactionSupport::Unknown
        {
            return page.transaction_support.clone();
        }
        if let Some(st) = &self.structure
            && st.stats.transaction_support != TableTransactionSupport::Unknown
        {
            return st.stats.transaction_support.clone();
        }
        TableTransactionSupport::Unknown
    }

    pub fn can_edit_table(&self, policy: SafetyPolicy) -> Result<(), String> {
        if policy == SafetyPolicy::ReadOnly {
            return Err("Connection is Read-Only; editing is disabled".to_owned());
        }
        if self.object_kind != DbObjectKind::Table {
            return Err("Only base tables support inline row editing".to_owned());
        }
        match self.transaction_support() {
            TableTransactionSupport::Supported => Ok(()),
            TableTransactionSupport::Unsupported { engine } => Err(format!(
                "Table uses non-transactional storage engine '{engine}'; inline row edits are disabled to prevent partial commits"
            )),
            TableTransactionSupport::Unknown => Err(
                "Table storage engine transaction support is not yet verified; inline row edits are disabled"
                    .to_owned(),
            ),
        }
    }

    pub fn can_edit_existing_row(&self, policy: SafetyPolicy, row_idx: usize) -> Result<(), String> {
        self.can_edit_table(policy)?;
        let Some(page) = &self.page else {
            return Err("Load table page before editing existing rows".to_owned());
        };
        let Some(row) = page.rows.get(row_idx) else {
            return Err("Selected row is no longer present on this page".to_owned());
        };
        validate_row_editable(self.engine, &page.columns, row, page.raw_row(row_idx))
    }

    pub fn has_primary_key(&self) -> bool {
        self.columns()
            .is_some_and(|cols| cols.iter().any(|c| c.is_primary_key))
    }

    pub fn rebuild_diff_state(&mut self) {
        if self.staged.is_empty() {
            self.diff_state.set_files(Vec::new());
            return;
        }
        let Some(cols) = self.columns() else {
            self.diff_state.set_files(Vec::new());
            return;
        };
        let (before, after) = self.staged.build_diff_texts(&self.schema, &self.object_name, cols);
        let row_file = FileDiff::from_texts(format!("{}.{}.rows", self.schema, self.object_name), &before, &after);
        let mut files = vec![row_file];
        match self
            .staged
            .build_transaction_sql_for_engine(self.engine, &self.schema, &self.object_name, cols)
        {
            Ok(sql) => {
                files.push(FileDiff::between(
                    None,
                    Some(format!("{}.{}.sql", self.schema, self.object_name)),
                    "",
                    &sql,
                ));
            }
            Err(err) => {
                files.push(FileDiff::between(
                    None,
                    Some(format!("{}.{}.warning.txt", self.schema, self.object_name)),
                    "",
                    &err.to_string(),
                ));
            }
        }
        self.diff_state.set_files(files);
    }
}

pub const QUERY_LIMIT_OPTIONS: &[(Option<usize>, &str)] = &[
    (Some(100), "Show up to 100 rows"),
    (Some(500), "Show up to 500 rows"),
    (Some(1000), "Show up to 1,000 rows"),
    (Some(5000), "Show up to 5,000 rows"),
    (None, "Show all rows"),
];

pub struct QueryResultTabState {
    pub statement: QueryStatementResult,
    pub pending_statement: Option<QueryStatementResult>,
    pub table_key: String,
    pub table: TableState,
    pub selection: GridSelection,
    pub editing_cell: Option<ActiveCellEdit>,
    pub row_menu: Option<(RowKey, PointerPress)>,
    pub space_menu: Option<PointerPress>,
    pub staged: StagedChanges,
    pub staged_gen: u64,
    pub commit_staged_gen: Option<u64>,
    pub diff_drawer_open: bool,
    pub diff_state: DiffState,
    pub committing: bool,
    pub commit_req_id: Option<RequestId>,
    pub commit_error: Option<String>,
    pub fk_peek: Option<FkPeekState>,
    pub refreshing: bool,
    pub refresh_req_id: Option<RequestId>,
}

impl QueryResultTabState {
    pub fn new(tab_id: TabId, result_gen: u64, idx: usize, statement: QueryStatementResult) -> Self {
        let table_key = if result_gen == 0 {
            format!("tb-qres-{}-{idx}", tab_id.get())
        } else {
            format!("tb-qres-{}-{result_gen}-{idx}", tab_id.get())
        };
        Self {
            statement,
            pending_statement: None,
            table: TableState::new().key(table_key.clone()),
            table_key,
            selection: GridSelection::None,
            editing_cell: None,
            row_menu: None,
            space_menu: None,
            staged: StagedChanges::new(),
            staged_gen: 0,
            commit_staged_gen: None,
            diff_drawer_open: false,
            diff_state: DiffState::default(),
            committing: false,
            commit_req_id: None,
            commit_error: None,
            fk_peek: None,
            refreshing: false,
            refresh_req_id: None,
        }
    }

    fn clear_selection(&mut self) {
        self.selection = GridSelection::None;
        self.editing_cell = None;
        self.table.clear_selection();
    }

    fn clear_staged(&mut self) {
        self.staged.clear();
        self.mark_staged_mutated();
    }

    pub fn mark_staged_mutated(&mut self) {
        self.staged_gen = self.staged_gen.wrapping_add(1);
        if let Some(RowKey::Draft(id)) = self.selection.row()
            && self.staged.insert_row(id).is_none()
        {
            self.clear_selection();
        }
    }

    pub fn edit_target(&self) -> Option<&QueryEditTarget> {
        self.statement.edit_target.as_ref()
    }

    pub fn transaction_support(&self, engine: DbEngine) -> TableTransactionSupport {
        if engine != DbEngine::Mysql {
            return TableTransactionSupport::Supported;
        }
        self.edit_target()
            .map_or(TableTransactionSupport::Unknown, |t| t.transaction_support.clone())
    }

    pub fn can_edit_target(&self, engine: DbEngine, policy: SafetyPolicy) -> Result<&QueryEditTarget, String> {
        if policy == SafetyPolicy::ReadOnly {
            return Err("Connection is Read-Only; editing is disabled".to_owned());
        }
        let Some(target) = self.edit_target() else {
            return Err("Query results can only be edited when selecting from a single base table".to_owned());
        };
        if target.object_kind != DbObjectKind::Table {
            return Err("Only base tables support inline row editing".to_owned());
        }
        match self.transaction_support(engine) {
            TableTransactionSupport::Supported => Ok(target),
            TableTransactionSupport::Unsupported { engine } => Err(format!(
                "Table uses non-transactional storage engine '{engine}'; inline row edits are disabled to prevent partial commits"
            )),
            TableTransactionSupport::Unknown => Err(
                "Table storage engine transaction support is not yet verified; inline row edits are disabled"
                    .to_owned(),
            ),
        }
    }

    pub fn can_edit_existing_row(&self, engine: DbEngine, policy: SafetyPolicy, row_idx: usize) -> Result<(), String> {
        let target = self.can_edit_target(engine, policy)?;
        let Some(row) = self.statement.rows.get(row_idx) else {
            return Err("Selected row is no longer present in this result".to_owned());
        };
        validate_row_editable_with_sources(
            engine,
            &target.column_sources,
            target.has_all_primary_keys,
            target.table_has_primary_key(),
            row,
            self.statement.raw_row(row_idx),
        )
    }

    pub fn can_edit_cell(
        &self,
        engine: DbEngine,
        policy: SafetyPolicy,
        row_key: RowKey,
        col_idx: usize,
    ) -> Result<(), String> {
        let target = self.can_edit_target(engine, policy)?;
        if target.source_column(col_idx).is_none() {
            let col_name = self
                .statement
                .columns
                .get(col_idx)
                .map_or("this column", |c| c.name.as_str());
            return Err(format!(
                "Column '{col_name}' is computed or duplicated and cannot be edited"
            ));
        }
        if let RowKey::Existing(idx) = row_key {
            self.can_edit_existing_row(engine, policy, idx)?;
        }
        Ok(())
    }

    pub fn all_foreign_keys(&self) -> Vec<ForeignKeyRef> {
        self.edit_target()
            .map(|t| t.all_foreign_keys().into_iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn resolve_fk_for_row(&self, fk: &ForeignKeyRef, row_key: RowKey) -> Option<Vec<FkLookupComponent>> {
        if !fk.is_resolvable() {
            return None;
        }
        let target = self.edit_target()?;
        let mut components = Vec::with_capacity(fk.source_columns.len());
        for (src_col, dst_col) in fk.source_columns.iter().zip(fk.target_columns.iter()) {
            let col_idx = target
                .column_sources
                .iter()
                .position(|opt| opt.as_ref().is_some_and(|c| c.name == *src_col))?;
            let source_col = target.source_column(col_idx)?;
            let val = self.effective_cell(row_key, col_idx);
            if val.is_null() {
                return None;
            }
            let raw_value = self.effective_raw_cell(row_key, col_idx);
            if raw_value.as_ref().is_some_and(RawCellValue::is_null) {
                return None;
            }
            components.push(FkLookupComponent {
                target_column: dst_col.clone(),
                source_col: source_col.clone(),
                value: val,
                raw_value,
            });
        }
        Some(components)
    }

    pub fn rebuild_diff_state(&mut self, engine: DbEngine) {
        if self.staged.is_empty() {
            self.diff_state.set_files(Vec::new());
            return;
        }
        let Some(target) = self.edit_target() else {
            self.diff_state.set_files(Vec::new());
            return;
        };
        let (before, after) =
            self.staged
                .build_diff_texts_with_sources(&target.schema, &target.table, &target.column_sources);
        let row_file = FileDiff::from_texts(format!("{}.{}.rows", target.schema, target.table), &before, &after);
        let mut files = vec![row_file];
        match self.staged.build_transaction_sql_with_sources(
            engine,
            &target.schema,
            &target.table,
            &target.column_sources,
            &target.table_columns,
        ) {
            Ok(sql) => {
                files.push(FileDiff::between(
                    None,
                    Some(format!("{}.{}.sql", target.schema, target.table)),
                    "",
                    &sql,
                ));
            }
            Err(err) => {
                files.push(FileDiff::between(
                    None,
                    Some(format!("{}.{}.warning.txt", target.schema, target.table)),
                    "",
                    &err.to_string(),
                ));
            }
        }
        self.diff_state.set_files(files);
    }

    pub fn apply_refreshed_statement(
        &mut self,
        engine: DbEngine,
        statement: QueryStatementResult,
        clear_staged: bool,
    ) {
        let row_count = statement.rows.len();
        let col_count = statement.columns.len();
        self.statement = statement;
        self.pending_statement = None;
        if clear_staged {
            self.editing_cell = None;
            self.clear_staged();
            self.rebuild_diff_state(engine);
        } else if self.editing_cell.as_ref().is_some_and(|e| e.col_idx >= col_count) {
            self.editing_cell = None;
        }
        if let Some(RowKey::Existing(sel)) = self.selection.row()
            && sel >= row_count
        {
            self.clear_selection();
        } else if let GridSelection::Cell(row_key, col_idx) = self.selection
            && col_idx >= col_count
        {
            self.selection = GridSelection::Row(row_key);
        }
    }

    pub fn apply_pending_statement_if_clean(&mut self, engine: DbEngine) {
        if !self.committing
            && !self.staged.has_changes()
            && let Some(deferred) = self.pending_statement.take()
        {
            self.apply_refreshed_statement(engine, deferred, true);
        }
    }
}

#[derive(Clone, Debug)]
struct HistoryIndicatorCache {
    text: String,
    engine: DbEngine,
    sql_mode: SqlSessionMode,
    current_key: Option<(usize, usize)>,
    current_excluded: bool,
    buffer_excluded: Option<bool>,
}

pub(crate) const FRESH_EXPLAIN: &str = "Select the statement and run Explain again before analyzing it.";

#[derive(PartialEq, Eq)]
pub(crate) struct ExplainContext {
    connect_req_id: RequestId,
    database: String,
    sql_mode: SqlSessionMode,
}

pub struct QueryTabState {
    pub tab_id: TabId,
    pub title: String,
    pub saved_query_id: Option<SavedQueryId>,
    pub editor: TextEdit,
    pub saved_snapshot: String,
    pub(crate) saving: bool,
    pub row_limit: Option<usize>,
    pub limit_dropdown_open: bool,
    pub(crate) actions_menu: MenuState,
    pub record_history_override: Option<bool>,
    pub split_ratio: f32,
    pub running: bool,
    pub cancelling: bool,
    pub active_req_id: Option<RequestId>,
    pub elapsed_ms: u64,
    pub result_gen: u64,
    pub results: Vec<QueryResultTabState>,
    pub active_result: usize,
    pub batch_error: Option<String>,
    pub batch_cancelled: bool,
    pub total_duration_ms: Option<u64>,
    pub explain_plan: Option<ExplainPlan>,
    pub(crate) explain_context: Option<ExplainContext>,
    pub explain_loading: bool,
    pub explain_req_id: Option<RequestId>,
    pub explain_error: Option<String>,
    pub show_explain: bool,
    pub explain_raw_json: bool,
    pub inspector_search: TextEdit,
    pub inspector_json_pretty: bool,
    history_indicator_cache: RefCell<Option<HistoryIndicatorCache>>,
    history_indicator_computes: Cell<usize>,
}

impl QueryTabState {
    pub fn new(
        tab_id: TabId,
        title: String,
        initial_sql: String,
        saved_query_id: Option<SavedQueryId>,
    ) -> Self {
        let editor = TextEdit::new(&initial_sql).with_line_home_end(true);
        Self {
            tab_id,
            title,
            saved_query_id,
            editor,
            saved_snapshot: initial_sql,
            saving: false,
            row_limit: Some(1000),
            limit_dropdown_open: false,
            actions_menu: MenuState::new(),
            record_history_override: None,
            split_ratio: 0.42,
            running: false,
            cancelling: false,
            active_req_id: None,
            elapsed_ms: 0,
            result_gen: 0,
            results: Vec::new(),
            active_result: 0,
            batch_error: None,
            batch_cancelled: false,
            total_duration_ms: None,
            explain_plan: None,
            explain_context: None,
            explain_loading: false,
            explain_req_id: None,
            explain_error: None,
            show_explain: false,
            explain_raw_json: false,
            inspector_search: TextEdit::new(""),
            inspector_json_pretty: true,
            history_indicator_cache: RefCell::new(None),
            history_indicator_computes: Cell::new(0),
        }
    }

    pub fn from_persisted(tab_id: TabId, persisted: PersistedQueryTab) -> Self {
        let mut tab = Self::new(tab_id, persisted.title, persisted.sql, persisted.saved_query_id);
        tab.saved_snapshot = persisted.saved_snapshot;
        tab
    }

    pub fn is_dirty(&self) -> bool {
        if self.saved_query_id.is_some() {
            self.editor.text != self.saved_snapshot
        } else {
            !self.editor.text.trim().is_empty() && self.editor.text != self.saved_snapshot
        }
    }

    pub fn cursor_line_col(&self) -> (usize, usize) {
        cursor_line_col(&self.editor.text, self.editor.focus)
    }

    pub fn row_limit_label(&self) -> &'static str {
        QUERY_LIMIT_OPTIONS
            .iter()
            .find(|(limit, _)| *limit == self.row_limit)
            .map_or("Custom display limit", |(_, label)| *label)
    }

    pub fn effective_record_history(&self, global_enabled: bool) -> bool {
        self.record_history_override.unwrap_or(global_enabled)
    }

    #[doc(hidden)]
    pub fn history_indicator_compute_count(&self) -> usize {
        self.history_indicator_computes.get()
    }

    pub fn history_indicator_exclusions(
        &self,
        engine: DbEngine,
        sql_mode: SqlSessionMode,
    ) -> (bool, bool) {
        let current_excluded = self.current_query_sets_credentials_with_session(engine, sql_mode.clone());
        if current_excluded {
            return (true, false);
        }
        let buffer_excluded = self.any_query_sets_credentials_with_session(engine, sql_mode);
        (false, buffer_excluded)
    }

    pub fn current_query_sets_credentials(
        &self,
        engine: DbEngine,
        mysql_mode: Option<MysqlQuoteMode>,
    ) -> bool {
        self.current_query_sets_credentials_with_session(engine, SqlSessionMode::mysql(mysql_mode))
    }

    pub fn current_query_sets_credentials_with_session(
        &self,
        engine: DbEngine,
        sql_mode: SqlSessionMode,
    ) -> bool {
        let cur_key = (self.editor.anchor, self.editor.focus);
        {
            let cache = self.history_indicator_cache.borrow();
            if let Some(entry) = cache.as_ref()
                && entry.engine == engine
                && entry.sql_mode == sql_mode
                && entry.text == self.editor.text
                && entry.current_key == Some(cur_key)
            {
                return entry.current_excluded;
            }
        }
        self.history_indicator_computes
            .set(self.history_indicator_computes.get() + 1);
        let computed = statements_for_current(&self.editor, engine, sql_mode.clone()).is_some_and(
            |(stmts, executed_sql_text)| {
                batch_sets_credentials_with_session_mode(engine, &stmts, &executed_sql_text, sql_mode.clone())
            },
        );
        let mut cache = self.history_indicator_cache.borrow_mut();
        match cache.as_mut() {
            Some(entry)
                if entry.engine == engine
                    && entry.sql_mode == sql_mode
                    && entry.text == self.editor.text =>
            {
                entry.current_key = Some(cur_key);
                entry.current_excluded = computed;
            }
            _ => {
                *cache = Some(HistoryIndicatorCache {
                    text: self.editor.text.clone(),
                    engine,
                    sql_mode,
                    current_key: Some(cur_key),
                    current_excluded: computed,
                    buffer_excluded: None,
                });
            }
        }
        computed
    }

    pub fn any_query_sets_credentials(
        &self,
        engine: DbEngine,
        mysql_mode: Option<MysqlQuoteMode>,
    ) -> bool {
        self.any_query_sets_credentials_with_session(engine, SqlSessionMode::mysql(mysql_mode))
    }

    pub fn any_query_sets_credentials_with_session(
        &self,
        engine: DbEngine,
        sql_mode: SqlSessionMode,
    ) -> bool {
        {
            let cache = self.history_indicator_cache.borrow();
            if let Some(entry) = cache.as_ref()
                && entry.engine == engine
                && entry.sql_mode == sql_mode
                && entry.text == self.editor.text
                && let Some(cached) = entry.buffer_excluded
            {
                return cached;
            }
        }
        self.history_indicator_computes
            .set(self.history_indicator_computes.get() + 1);
        let computed = statements_for_all(&self.editor.text, engine, sql_mode.clone()).is_some_and(
            |(stmts, executed_sql_text)| {
                batch_sets_credentials_with_session_mode(engine, &stmts, &executed_sql_text, sql_mode.clone())
            },
        );
        let mut cache = self.history_indicator_cache.borrow_mut();
        match cache.as_mut() {
            Some(entry)
                if entry.engine == engine
                    && entry.sql_mode == sql_mode
                    && entry.text == self.editor.text =>
            {
                entry.buffer_excluded = Some(computed);
            }
            _ => {
                *cache = Some(HistoryIndicatorCache {
                    text: self.editor.text.clone(),
                    engine,
                    sql_mode,
                    current_key: None,
                    current_excluded: false,
                    buffer_excluded: Some(computed),
                });
            }
        }
        computed
    }

    pub fn active_result_state(&self) -> Option<&QueryResultTabState> {
        self.results.get(self.active_result)
    }

    pub fn active_result_state_mut(&mut self) -> Option<&mut QueryResultTabState> {
        self.results.get_mut(self.active_result)
    }

    pub fn active_result_if_visible(&self) -> Option<&QueryResultTabState> {
        (!self.show_explain).then(|| self.active_result_state()).flatten()
    }

    pub fn active_result_if_visible_mut(&mut self) -> Option<&mut QueryResultTabState> {
        (!self.show_explain)
            .then(|| self.active_result_state_mut())
            .flatten()
    }

    pub fn has_staged_changes(&self) -> bool {
        self.results.iter().any(|r| r.staged.has_changes())
    }

    pub fn total_staged_change_count(&self) -> usize {
        self.results.iter().map(|r| r.staged.change_count()).sum()
    }

    pub fn is_committing(&self) -> bool {
        self.results.iter().any(|r| r.committing)
    }

    pub fn first_dirty_result_idx(&self) -> Option<usize> {
        self.results
            .iter()
            .position(|r| r.staged.has_changes() || r.committing)
    }

    pub(crate) fn analyze_sql(&self, session: &SessionState) -> Option<&str> {
        let context = self.explain_context.as_ref()?;
        if !self.show_explain || self.explain_loading || self.explain_error.is_some()
            || session.explain_context().as_ref() != Some(context)
        {
            return None;
        }
        let sql = self.explain_plan.as_ref()?.sql.as_str();
        (!sql.trim().is_empty()).then_some(sql)
    }

    fn check_rerun(&mut self, engine: DbEngine) -> Result<(), &'static str> {
        if let Some(idx) = self.results.iter().position(|r| r.editing_cell.is_some()) {
            self.active_result = idx;
            self.show_explain = false;
            return Err("Finish or cancel the cell edit before re-running query");
        }
        if let Some(idx) = self.first_dirty_result_idx() {
            self.active_result = idx;
            self.show_explain = false;
            self.results[idx].rebuild_diff_state(engine);
            self.results[idx].diff_drawer_open = true;
            return Err("Commit or discard staged changes before re-running query");
        }
        Ok(())
    }

    fn finish_query(&mut self, result: Result<QueryBatchResult, tb_core::DbError>) {
        self.running = false;
        self.cancelling = false;
        self.active_req_id = None;
        let batch = match result {
            Ok(batch) => batch,
            Err(err) => {
                self.batch_cancelled = matches!(err, tb_core::DbError::Cancelled);
                // SessionDisconnected owns the recovery UI, including for background tabs.
                self.batch_error = (!matches!(err, tb_core::DbError::Disconnected)).then(|| err.to_string());
                return;
            }
        };
        self.elapsed_ms = batch.total_elapsed_ms;
        self.total_duration_ms = Some(batch.total_elapsed_ms);
        self.batch_cancelled = batch.cancelled;
        // A cancelled statement can arrive as an error-only batch. Keep completed statements
        // from a partial run, but don't replace previous rows with just a cancellation.
        if batch.cancelled && batch.results.iter().all(|r| r.error.is_some()) {
            self.batch_error = Some("Query cancelled".to_owned());
            return;
        }
        if self.first_dirty_result_idx().is_some() || self.results.iter().any(|r| r.editing_cell.is_some()) {
            self.batch_cancelled = false;
            let message = if batch.cancelled {
                "Query cancelled. Partial results hidden to preserve edits."
            } else {
                "New results hidden to preserve edits."
            };
            self.batch_error = Some(message.to_owned());
            return;
        }
        self.batch_error = None;
        self.replace_results(batch.results);
        if self.results.len() == 1
            && let Some(plan) = ExplainPlan::try_extract_from_result(&self.results[0].statement)
        {
            // A result shaped like a plan may contain a whole EXPLAIN command or unrelated SQL.
            self.explain_context = None;
            self.explain_plan = Some(plan);
            self.explain_error = None;
            self.show_explain = true;
        }
    }

    pub fn replace_results(&mut self, statements: Vec<QueryStatementResult>) {
        self.result_gen = self.result_gen.wrapping_add(1);
        let tab_id = self.tab_id;
        let result_gen = self.result_gen;
        self.results = statements
            .into_iter()
            .enumerate()
            .map(|(idx, statement)| QueryResultTabState::new(tab_id, result_gen, idx, statement))
            .collect();
        self.active_result = 0;
    }
}

pub enum TabContent {
    Table(Box<TableTabState>),
    Query(Box<QueryTabState>),
}

pub struct WorkspaceTab {
    pub id: TabId,
    pub content: TabContent,
}

#[derive(Clone, Copy, Debug)]
enum CloseTarget {
    Tab(SessionId, TabId),
    Session(SessionId),
    App,
    Restart,
}

#[derive(Clone, Debug)]
pub(crate) struct CloseRequest {
    target: CloseTarget,
    // Consent applies only to the text shown in this close sequence.
    discarded: HashMap<TabId, String>,
}

impl CloseRequest {
    fn new(target: CloseTarget) -> Self {
        Self { target, discarded: HashMap::new() }
    }

    fn includes(&self, sid: SessionId, tid: TabId) -> bool {
        match self.target {
            CloseTarget::Tab(session, tab) => sid == session && tid == tab,
            CloseTarget::Session(session) => sid == session,
            CloseTarget::App | CloseTarget::Restart => true,
        }
    }
}

enum CloseBlocker {
    InlineEdit(Option<usize>),
    Staged,
    Running(&'static str),
}

impl WorkspaceTab {
    fn has_staged_work(&self) -> bool {
        match &self.content {
            TabContent::Table(t) => t.staged.has_changes() || t.committing,
            TabContent::Query(q) => q.has_staged_changes() || q.is_committing(),
        }
    }

    fn close_blocker(&self) -> Option<CloseBlocker> {
        match &self.content {
            TabContent::Table(t) if t.editing_cell.is_some() => return Some(CloseBlocker::InlineEdit(None)),
            TabContent::Query(q) => {
                if q.saving {
                    return Some(CloseBlocker::Running("Wait for the query to finish saving before closing."));
                }
                if q.running {
                    return Some(CloseBlocker::Running("Cancel the query or wait for it to finish before closing."));
                }
                if q.explain_loading {
                    return Some(CloseBlocker::Running("Wait for the query plan to finish before closing."));
                }
                if let Some(index) = q.results.iter().position(|r| r.editing_cell.is_some()) {
                    return Some(CloseBlocker::InlineEdit(Some(index)));
                }
            }
            _ => {}
        }
        self.has_staged_work().then_some(CloseBlocker::Staged)
    }

    fn recover_inline_editor(&mut self, result: Option<usize>, tx: &mut Tx) {
        let (key, state, columns, edit) = match &mut self.content {
            TabContent::Table(tab) => {
                tab.view_mode = TableViewMode::Data;
                let Some(page) = &tab.page else { return };
                (format!("tb-data-{}", tab.tab_id.get()), &mut tab.data_table, &page.columns, &tab.editing_cell)
            }
            TabContent::Query(q) => {
                let Some(index) = result else { return };
                q.show_explain = false;
                q.active_result = index;
                let Some(res) = q.active_result_state_mut() else { return };
                (res.table_key.clone(), &mut res.table, &res.statement.columns, &res.editing_cell)
            }
        };
        if let Some(edit) = edit {
            crate::views::table_grid::reveal_edit_column(&key, state, columns, result.is_some(), edit.col_idx, tx);
            edit.row_key.focus_editor(key, tx);
        }
    }

    fn editing_cell_mut(&mut self) -> Option<&mut Option<ActiveCellEdit>> {
        match &mut self.content {
            TabContent::Table(tab) => Some(&mut tab.editing_cell),
            TabContent::Query(q) => Some(&mut q.active_result_if_visible_mut()?.editing_cell),
        }
    }

    pub fn new_table(
        id: TabId,
        engine: DbEngine,
        schema: String,
        object_name: String,
        object_kind: DbObjectKind,
        page_req: Option<RequestId>,
        structure_req: Option<RequestId>,
    ) -> Self {
        Self {
            id,
            content: TabContent::Table(Box::new(TableTabState::new(
                id,
                engine,
                schema,
                object_name,
                object_kind,
                page_req,
                structure_req,
            ))),
        }
    }

    pub fn new_query(
        id: TabId,
        title: String,
        initial_sql: String,
        saved_query_id: Option<SavedQueryId>,
    ) -> Self {
        Self {
            id,
            content: TabContent::Query(Box::new(QueryTabState::new(
                id,
                title,
                initial_sql,
                saved_query_id,
            ))),
        }
    }

    pub fn from_persisted_query(id: TabId, persisted: PersistedQueryTab) -> Self {
        Self {
            id,
            content: TabContent::Query(Box::new(QueryTabState::from_persisted(id, persisted))),
        }
    }

    pub fn title(&self) -> &str {
        match &self.content {
            TabContent::Table(t) => &t.object_name,
            TabContent::Query(q) => &q.title,
        }
    }

    pub fn schema_and_name(&self) -> Option<(&str, &str)> {
        match &self.content {
            TabContent::Table(t) => Some((&t.schema, &t.object_name)),
            TabContent::Query(_) => None,
        }
    }

    pub fn object_kind(&self) -> Option<DbObjectKind> {
        match &self.content {
            TabContent::Table(t) => Some(t.object_kind),
            TabContent::Query(_) => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        match &self.content {
            TabContent::Table(t) => t.page_loading || t.structure_loading || t.committing,
            TabContent::Query(q) => {
                q.running || q.saving || q.explain_loading || q.results.iter().any(|r| r.committing || r.refreshing)
            }
        }
    }

    pub fn has_error(&self) -> bool {
        match &self.content {
            TabContent::Table(t) => {
                t.page_error.is_some()
                    || t.filter_error.is_some()
                    || t.structure_error.is_some()
                    || t.commit_error.is_some()
            }
            TabContent::Query(q) => {
                q.batch_error.is_some()
                    || q.explain_error.is_some()
                    || q.results
                        .iter()
                        .any(|r| r.statement.error.is_some() || r.commit_error.is_some())
            }
        }
    }

    pub fn as_table(&self) -> Option<&TableTabState> {
        match &self.content {
            TabContent::Table(t) => Some(t),
            TabContent::Query(_) => None,
        }
    }

    pub fn as_table_mut(&mut self) -> Option<&mut TableTabState> {
        match &mut self.content {
            TabContent::Table(t) => Some(t),
            TabContent::Query(_) => None,
        }
    }

    pub fn as_query(&self) -> Option<&QueryTabState> {
        match &self.content {
            TabContent::Query(q) => Some(q),
            TabContent::Table(_) => None,
        }
    }

    pub fn as_query_mut(&mut self) -> Option<&mut QueryTabState> {
        match &mut self.content {
            TabContent::Query(q) => Some(q),
            TabContent::Table(_) => None,
        }
    }
}

pub fn parse_tab_id(raw: &str) -> Option<TabId> {
    raw.strip_prefix("tab-")
        .and_then(|num| num.parse::<u64>().ok())
        .map(TabId::new)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconnectContext {
    pub active_database: Option<String>,
    pub active_schema: Option<String>,
    pub selected_object: Option<(String, String)>,
}

pub struct SessionState {
    pub id: SessionId,
    pub profile: ConnectionProfile,
    pub profile_out_of_sync: bool,
    pub target_database: Option<String>,
    // PostgreSQL can connect to a default database before the user picks one to browse.
    implicit_database: Option<String>,
    pub session_password: Option<String>,
    pub latest_req_id: RequestId,
    pub active_connect_req_id: RequestId,
    pub pending_db_switch_req: Option<RequestId>,
    pub status: ConnectionState,
    pub reconnect_context: ReconnectContext,
    pub sidebar_tab: SidebarTab,
    sidebar_searches: [TextEdit; SidebarTab::ALL.len()],
    pub show_system_schemas: bool,
    /// Follow available height until the user toggles or resizes the console.
    pub console_open: Option<bool>,
    pub console_height: f32,
    console_drag_saved_height: Option<f32>,
    pub console_entries: Vec<ConsoleLogEntry>,
    pub schema_dropdown_open: bool,
    pub sidebar_obj_menu: Option<(String, String, PointerPress)>,
    pub workspace_menu: Option<PointerPress>,
    pub sidebar_pane: PaneState,
    pub inspector_pane: PaneState,
    inspector_forced: bool,
    pub tabs: Vec<WorkspaceTab>,
    pub active_tab: Option<TabId>,
    pub tab_drag: TabDragState,
    pub saved_queries: Vec<SavedQuery>,
    pub query_history: Vec<QueryHistoryEntry>,
    pub query_seq: u64,
    pub(crate) workspace_scope: Option<String>,
    pub(crate) workspace_dirty: bool,
}

impl SessionState {
    pub fn new(id: SessionId, profile: ConnectionProfile, req_id: RequestId) -> Self {
        let target_database = profile.database.clone();
        Self {
            id,
            profile,
            profile_out_of_sync: false,
            target_database,
            implicit_database: None,
            session_password: None,
            latest_req_id: req_id,
            active_connect_req_id: req_id,
            pending_db_switch_req: None,
            status: ConnectionState::Connecting,
            reconnect_context: ReconnectContext::default(),
            sidebar_tab: SidebarTab::Items,
            sidebar_searches: std::array::from_fn(|_| TextEdit::new("")),
            show_system_schemas: false,
            console_open: None,
            console_height: CONSOLE_DEFAULT_HEIGHT,
            console_drag_saved_height: None,
            console_entries: Vec::new(),
            schema_dropdown_open: false,
            sidebar_obj_menu: None,
            workspace_menu: None,
            sidebar_pane: PaneState::new(260.0).range(180.0, 440.0),
            inspector_pane: PaneState::new(292.0).range(220.0, 480.0),
            inspector_forced: false,
            tabs: Vec::new(),
            active_tab: None,
            tab_drag: TabDragState::new(),
            saved_queries: Vec::new(),
            query_history: Vec::new(),
            query_seq: 1,
            workspace_scope: None,
            workspace_dirty: false,
        }
    }

    pub fn has_query_tabs(&self) -> bool {
        self.tabs.iter().any(|t| matches!(t.content, TabContent::Query(_)))
    }

    pub fn workspace_query_snapshot(&self) -> DatabaseWorkspaceState {
        let mut query_tabs = Vec::new();
        let mut active_query_index = None;
        for tab in &self.tabs {
            let TabContent::Query(q) = &tab.content else {
                continue;
            };
            if q.saved_query_id.is_none() && q.editor.text.trim().is_empty() {
                continue;
            }
            if self.active_tab == Some(tab.id) {
                active_query_index = Some(query_tabs.len());
            }
            query_tabs.push(PersistedQueryTab {
                title: q.title.clone(),
                sql: q.editor.text.clone(),
                saved_query_id: q.saved_query_id,
                saved_snapshot: q.saved_snapshot.clone(),
            });
        }
        DatabaseWorkspaceState {
            query_tabs,
            active_query_index,
        }
    }

    pub fn current_database_name(&self) -> Option<&str> {
        match &self.status {
            ConnectionState::Connected(data) => data.active_database.as_deref(),
            _ => self
                .reconnect_context
                .active_database
                .as_deref()
                .or(self.target_database.as_deref())
                .or(self.profile.database.as_deref()),
        }
    }

    pub fn rail_short_label(&self) -> String {
        if self.profile.engine == DbEngine::Sqlite {
            if !self.profile.name.trim().is_empty() {
                return self.profile.name.clone();
            }
            if let Some(stem) = self
                .profile
                .file_path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .filter(|s| !s.trim().is_empty())
            {
                return stem.to_owned();
            }
            return "sqlite".to_owned();
        }
        self.current_database_name()
            .filter(|db| !db.trim().is_empty())
            .map_or_else(|| self.profile.name.clone(), str::to_owned)
    }

    pub fn staged_edit_count(&self) -> usize {
        self.tabs
            .iter()
            .map(|tab| match &tab.content {
                TabContent::Table(t) => t.staged.change_count(),
                TabContent::Query(q) => q.total_staged_change_count(),
            })
            .sum()
    }

    pub fn has_running_activity(&self) -> bool {
        matches!(
            self.status,
            ConnectionState::Connecting | ConnectionState::Reconnecting
        ) || self.pending_db_switch_req.is_some()
            || self.tabs.iter().any(|tab| match &tab.content {
                TabContent::Table(t) => t.committing,
                TabContent::Query(q) => q.running || q.explain_loading || q.is_committing(),
            })
    }

    pub fn set_status(&mut self, next: ConnectionState) {
        if let ConnectionState::Connected(ref data) = self.status {
            self.reconnect_context = ReconnectContext {
                active_database: data.active_database.clone(),
                active_schema: data.active_schema.clone(),
                selected_object: data.selected_object.clone(),
            };
        }
        self.status = next;
    }

    pub fn mysql_quote_mode(&self) -> Option<MysqlQuoteMode> {
        self.status.as_connected().and_then(|c| c.mysql_quote_mode)
    }

    pub fn mysql_grid_quote_mode(&self) -> Option<MysqlQuoteMode> {
        self.status.as_connected().and_then(|c| c.mysql_grid_quote_mode)
    }

    pub fn postgres_session_mode(&self) -> Option<PostgresSessionMode> {
        self.status
            .as_connected()
            .and_then(|c| c.postgres_session_mode.clone())
    }

    pub fn postgres_standard_conforming_strings(&self) -> Option<bool> {
        self.postgres_session_mode()
            .map(|mode| mode.standard_conforming_strings)
    }

    pub fn sql_mode(&self) -> SqlSessionMode {
        SqlSessionMode {
            mysql: self.mysql_quote_mode(),
            postgres: self.postgres_session_mode(),
        }
    }

    pub(crate) fn explain_context(&self) -> Option<ExplainContext> {
        if self.pending_db_switch_req.is_some() || !self.profile.engine.supports_explain_analyze() {
            return None;
        }
        let database = self.status.as_connected()?.active_database.as_ref()?;
        Some(ExplainContext {
            connect_req_id: self.active_connect_req_id,
            database: database.clone(),
            sql_mode: self.sql_mode(),
        })
    }

    pub fn grid_sql_mode(&self) -> SqlSessionMode {
        SqlSessionMode {
            mysql: self.mysql_grid_quote_mode(),
            postgres: self.postgres_session_mode(),
        }
    }

    pub fn current_reconnect_context(&self) -> ReconnectContext {
        match &self.status {
            ConnectionState::Connected(data) => ReconnectContext {
                active_database: data.active_database.clone(),
                active_schema: data.active_schema.clone(),
                selected_object: data.selected_object.clone(),
            },
            _ => self.reconnect_context.clone(),
        }
    }

    pub fn first_dirty_table_tab_id(&self) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|tab| tab.has_staged_work())
            .map(|tab| tab.id)
    }

    pub fn has_staged_edits_or_committing(&self) -> bool {
        self.first_dirty_table_tab_id().is_some()
    }

    pub(crate) fn check_grid_ready(&self) -> Result<(), &'static str> {
        let committing = match self.active_tab().map(|tab| &tab.content) {
            Some(TabContent::Table(tab)) => tab.committing,
            Some(TabContent::Query(q)) if q.running => return Err("Previous results are read-only while the query runs"),
            Some(TabContent::Query(q)) => q.active_result_if_visible().is_some_and(|res| res.committing),
            None => false,
        };
        if committing {
            return Err("Wait for staged changes commit to finish before editing");
        }
        if self.pending_db_switch_req.is_some() {
            return Err("Wait for database switch to finish before editing");
        }
        Ok(())
    }

    fn editable_grid(&self, row: RowKey, col: usize) -> Result<Option<&dyn GridRows>, String> {
        self.check_grid_ready()?;
        let policy = self.profile.safety;
        let grid: &dyn GridRows = match self.active_tab().map(|tab| &tab.content) {
            Some(TabContent::Table(tab)) => {
                match row {
                    RowKey::Existing(idx) => tab.can_edit_existing_row(policy, idx)?,
                    RowKey::Draft(_) => tab.can_edit_table(policy)?,
                }
                tab.as_ref()
            }
            Some(TabContent::Query(q)) => {
                let Some(res) = q.active_result_if_visible() else { return Ok(None) };
                res.can_edit_cell(self.profile.engine, policy, row, col)?;
                res
            }
            None => return Ok(None),
        };
        if let RowKey::Existing(idx) = row
            && grid.staged().is_row_deleted(idx)
        {
            return Err("Undo deletion on this row before editing cells".to_owned());
        }
        Ok(Some(grid))
    }

    // Route through the normal grid validation without navigating to a background editor.
    fn stage_for_close(&mut self, tid: TabId, result: Option<usize>) -> Result<(), String> {
        let previous = self.active_tab.replace(tid);
        let previous_result = result.and_then(|index| {
            let q = self.active_query_tab_mut()?;
            let saved = (q.active_result, q.show_explain);
            q.active_result = index;
            q.show_explain = false;
            Some(saved)
        });
        let outcome = self.stage_inline_edit();
        if let Some(saved) = previous_result
            && let Some(q) = self.active_query_tab_mut()
        {
            (q.active_result, q.show_explain) = saved;
        }
        self.active_tab = previous;
        outcome
    }

    fn stage_inline_edit(&mut self) -> Result<(), String> {
        let Some(edit) = self.active_tab_mut()
            .and_then(WorkspaceTab::editing_cell_mut)
            .and_then(|edit| edit.as_ref())
        else {
            return Ok(());
        };
        let (row, col, value) = (edit.row_key, edit.col_idx, edit.value());
        self.apply_grid_edit(row, GridEdit::Set(col, value))
    }

    fn apply_grid_edit(&mut self, row: RowKey, edit: GridEdit) -> Result<(), String> {
        let engine = self.profile.engine;
        let policy = self.profile.safety;
        match &edit {
            GridEdit::Set(col, value) => {
                let Some(grid) = self.editable_grid(row, *col)? else { return Ok(()) };
                if *value == StagedCellValue::Null && grid.column(*col).is_some_and(|c| !c.nullable) {
                    return Err("Column is NOT NULL".to_owned());
                }
            }
            GridEdit::ToggleDelete => self.check_grid_ready()?,
        }
        let Some(tab) = self.active_tab_mut() else {
            return Ok(());
        };
        match &mut tab.content {
            TabContent::Table(tab) => {
                if matches!(edit, GridEdit::ToggleDelete) {
                    tab.can_edit_table(policy)?;
                    if let RowKey::Existing(idx) = row
                        && !tab.staged.is_row_deleted(idx)
                    {
                        tab.can_edit_existing_row(policy, idx)?;
                    }
                    tab.row_menu = None;
                }
                tab.editing_cell = None;
                let (rows, raw) = tab
                    .page
                    .as_ref()
                    .map_or((&[][..], &[][..]), |p| (&p.rows[..], &p.raw_rows[..]));
                if edit.apply(row, &mut tab.staged, rows, raw) {
                    tab.mark_staged_mutated();
                    tab.commit_error = None;
                    tab.rebuild_diff_state();
                    tab.apply_pending_page_if_clean();
                }
            }
            TabContent::Query(q) => {
                let Some(res) = q.active_result_if_visible_mut() else { return Ok(()) };
                if matches!(edit, GridEdit::ToggleDelete) {
                    res.can_edit_target(engine, policy)?;
                    if let RowKey::Existing(idx) = row
                        && !res.staged.is_row_deleted(idx)
                    {
                        res.can_edit_existing_row(engine, policy, idx)?;
                    }
                    res.row_menu = None;
                }
                res.editing_cell = None;
                if edit.apply(row, &mut res.staged, &res.statement.rows, &res.statement.raw_rows) {
                    res.mark_staged_mutated();
                    res.commit_error = None;
                    res.rebuild_diff_state(engine);
                    res.apply_pending_statement_if_clean(engine);
                }
            }
        }
        Ok(())
    }

    fn copy_pane_layout(&mut self, other: &Self) {
        self.sidebar_pane.set_width(other.sidebar_pane.width());
        self.sidebar_pane.set_open(other.sidebar_pane.is_open());
        self.inspector_pane.set_width(other.inspector_pane.width());
        self.inspector_pane.set_open(other.inspector_pane.is_open());
        self.inspector_forced = other.inspector_pane.is_open() && other.inspector_forced;
    }

    fn inspector_fits(&self, split_width: f32) -> bool {
        split_width - self.sidebar_pane.shown_width() - self.inspector_pane.width() >= WORKSPACE_MAIN_MIN_WIDTH
    }

    pub(crate) fn inspector_visible(&self, split_width: f32) -> bool {
        self.inspector_pane.is_open()
            && (self.inspector_forced || self.inspector_pane.is_resizing() || self.inspector_fits(split_width))
    }

    pub(crate) fn inspector_resized(&mut self, split_width: f32) {
        self.inspector_forced = self.inspector_pane.is_open() && !self.inspector_fits(split_width);
    }

    pub(crate) fn toggle_inspector(&mut self, split_width: f32) {
        self.inspector_pane.set_open(!self.inspector_visible(split_width));
        self.inspector_resized(split_width);
    }

    pub(crate) fn choosing_database(&self) -> bool {
        self.status.as_connected().is_some_and(|data| data.active_database.is_none())
    }

    pub(crate) fn console_visible(&self, workspace_height: f32) -> bool {
        self.console_open.unwrap_or(workspace_height >= 640.0 && !self.choosing_database())
    }

    pub fn console_max_height(container_h: f32) -> f32 {
        (container_h - CONSOLE_MIN_STAGE_HEIGHT).max(CONSOLE_MIN_HEIGHT)
    }

    pub fn clamped_console_height(&self, container_h: f32) -> f32 {
        let max_h = Self::console_max_height(container_h);
        if self.console_height.is_finite() {
            self.console_height.round().clamp(CONSOLE_MIN_HEIGHT, max_h)
        } else {
            CONSOLE_DEFAULT_HEIGHT.clamp(CONSOLE_MIN_HEIGHT, max_h)
        }
    }

    pub fn begin_console_drag(&mut self) {
        self.console_drag_saved_height = Some(self.console_height);
    }

    pub fn cancel_console_drag(&mut self) {
        if let Some(saved) = self.console_drag_saved_height.take() {
            self.console_height = saved;
        }
    }

    pub fn finish_console_drag(&mut self) {
        self.console_drag_saved_height = None;
    }

    pub fn set_console_height(&mut self, height: f32, container_h: f32) {
        if height.is_finite() {
            let max_h = Self::console_max_height(container_h);
            self.console_height = height.round().clamp(CONSOLE_MIN_HEIGHT, max_h);
            if self.console_drag_saved_height.is_none() {
                self.console_open = Some(true);
            }
        }
    }

    pub fn reset_console_height(&mut self) {
        self.console_open = Some(true);
        self.console_height = CONSOLE_DEFAULT_HEIGHT;
        self.console_drag_saved_height = None;
    }
    pub fn active_tab(&self) -> Option<&WorkspaceTab> {
        let active = self.active_tab?;
        self.tabs.iter().find(|t| t.id == active)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut WorkspaceTab> {
        let active = self.active_tab?;
        self.tabs.iter_mut().find(|t| t.id == active)
    }

    pub fn active_table_tab(&self) -> Option<&TableTabState> {
        self.active_tab().and_then(WorkspaceTab::as_table)
    }

    pub fn active_table_tab_mut(&mut self) -> Option<&mut TableTabState> {
        self.active_tab_mut().and_then(WorkspaceTab::as_table_mut)
    }

    pub fn active_query_tab(&self) -> Option<&QueryTabState> {
        self.active_tab().and_then(WorkspaceTab::as_query)
    }

    pub fn active_query_tab_mut(&mut self) -> Option<&mut QueryTabState> {
        self.active_tab_mut().and_then(WorkspaceTab::as_query_mut)
    }

    pub fn tab_mut(&mut self, tab_id: TabId) -> Option<&mut WorkspaceTab> {
        self.tabs.iter_mut().find(|t| t.id == tab_id)
    }

    pub fn sidebar_search(&self) -> &TextEdit {
        &self.sidebar_searches[self.sidebar_tab.index()]
    }

    pub fn filtered_objects(&self) -> Vec<&DbObject> {
        let Some(connected) = self.status.as_connected() else {
            return Vec::new();
        };
        let query = self.sidebar_searches[SidebarTab::Items.index()].text.trim().to_ascii_lowercase();
        connected
            .objects
            .iter()
            .filter(|obj| query.is_empty() || obj.name.to_ascii_lowercase().contains(&query))
            .collect()
    }

    pub fn visible_schemas(&self) -> Vec<&SchemaInfo> {
        let Some(connected) = self.status.as_connected() else {
            return Vec::new();
        };
        connected
            .schemas
            .iter()
            .filter(|s| self.show_system_schemas || !s.is_system)
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct PendingProfileSave {
    pub req_id: RequestId,
    pub profile: ConnectionProfile,
    pub previous_profile: Option<ConnectionProfile>,
    pub previous_folders: Vec<String>,
    pub next_store: StoreData,
    pub connect_after: bool,
    pub password_mutated: bool,
    pub deleting_credential: bool,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct PendingProfileDelete {
    pub req_id: RequestId,
    pub connection_id: ConnectionId,
    pub connection_name: String,
    pub previous_profile: ConnectionProfile,
    pub previous_folders: Vec<String>,
    pub next_store: StoreData,
}

pub struct AppState {
    pub store_path: PathBuf,
    pub settings_path: PathBuf,
    pub workspace_state_dir: Option<PathBuf>,
    pub persist_enabled: bool,
    pub store_load_error: Option<String>,
    pub connections: Vec<ConnectionProfile>,
    pub folders: Vec<String>,
    pub sort_order: SortOrder,
    pub sort_dropdown_open: bool,
    pub env_filter: Option<EnvTag>,
    pub launcher_search: TextEdit,
    pub launcher_selected: Option<ConnectionId>,
    pub launcher_context_menu: Option<(ConnectionId, PointerPress)>,
    pub delete_confirm_error: Option<String>,
    pub pending_profile_save: Option<PendingProfileSave>,
    pub pending_profile_delete: Option<PendingProfileDelete>,
    pub pending_credential_deletes: HashSet<ConnectionId>,
    pub sessions: IndexMap<SessionId, SessionState>,
    pub(crate) workspace_size: [f32; 2],
    pub session_rail_width: f32,
    pub session_rail_drag_saved_width: Option<f32>,
    pub rail_hovered_session: Option<SessionId>,
    pub rail_context_menu: Option<(SessionId, PointerPress)>,
    pub screen: Screen,
    pub overlay: OverlayState,
    pub menu_bar: MenuBarState,
    pub popup_menu: Option<PopupMenuRequest>,
    pub appearance: ColorScheme,
    pub record_query_history: bool,
    pub settings_save_error: Option<String>,
    pub settings_load_failed: bool,
    pub status_notice: Option<StatusNotice>,
    pub worker: Option<WorkerBridge>,
    pub update: UpdateUiState,
    pub update_bridge: Option<UpdateBridge>,
    workspace_states: HashMap<ConnectionId, ConnectionWorkspaceState>,
    workspace_load_errors: HashSet<ConnectionId>,
    workspace_persist_failed: HashSet<ConnectionId>,
    latest_workspace_save_req: HashMap<ConnectionId, RequestId>,
    latest_settings_save_req: Option<RequestId>,
    settings_backup_epoch: u64,
    workspace_autosave: WorkspaceAutosaveTimer,
    in_memory: bool,
    next_session_id: u64,
    next_tab_id: u64,
    next_req_id: u64,
    pub active_test_req_id: Option<RequestId>,
    pub active_cred_req_id: Option<RequestId>,
    pub fallback_pane: PaneState,
    pub fallback_edit: TextEdit,
    pub fallback_table: TableState,
    pub fallback_tab_drag: TabDragState,
    pub fallback_diff: DiffState,
    fallback_menu: MenuState,
}

pub const fn appearance_from_pref(pref: AppearancePreference) -> ColorScheme {
    match pref {
        AppearancePreference::System => ColorScheme::System,
        AppearancePreference::Light => ColorScheme::Light,
        AppearancePreference::Dark => ColorScheme::Dark,
    }
}

pub const fn pref_from_appearance(scheme: ColorScheme) -> AppearancePreference {
    match scheme {
        ColorScheme::System => AppearancePreference::System,
        ColorScheme::Light => AppearancePreference::Light,
        ColorScheme::Dark => AppearancePreference::Dark,
    }
}

impl AppState {
    pub fn init_default() -> Self {
        tb_core::migrate_legacy_storage();
        let (store_path, persist_enabled, store_result) = match ConnectionStore::open_default() {
            Ok(store) => {
                let path = store.path().to_path_buf();
                let result = store.load();
                (path, true, result)
            }
            Err(err) => (PathBuf::from("connections.json"), false, Err(err)),
        };
        let (settings_path, settings_result) = match SettingsStore::open_default() {
            Ok(store) => {
                let path = store.path().to_path_buf();
                let result = store.load();
                (path, result)
            }
            Err(err) => (PathBuf::from("settings.json"), Err(err)),
        };
        let mut state = Self::from_store_data(store_path, StoreData::default(), persist_enabled);
        state.apply_connections_load(store_result);
        state.settings_path = settings_path;
        state.workspace_state_dir = WorkspaceStateStore::default_dir().ok();
        state.apply_settings_load(settings_result);
        let worker = WorkerBridge::spawn();
        let update_bridge = worker
            .as_ref()
            .and_then(|w| UpdateBridge::start(&w.runtime_handle()));
        state.worker = worker;
        if let Some(ref bridge) = update_bridge {
            state.update.running_version = bridge.running_version.clone();
            state.update.snapshot = bridge.snapshot();
        }
        state.update_bridge = update_bridge;
        state
    }

    pub fn init_in_memory(data: StoreData) -> Self {
        let mut state = Self::from_store_data(PathBuf::from("in-memory-connections.json"), data, false);
        state.in_memory = true;
        state
    }

    fn from_store_data(store_path: PathBuf, mut data: StoreData, persist_enabled: bool) -> Self {
        data.sort(SortOrder::Name);
        let launcher_selected = data.connections.first().map(|c| c.id);
        Self {
            store_path,
            settings_path: PathBuf::from("in-memory-settings.json"),
            workspace_state_dir: None,
            persist_enabled,
            store_load_error: None,
            connections: data.connections,
            folders: data.folders,
            sort_order: SortOrder::Name,
            sort_dropdown_open: false,
            env_filter: None,
            launcher_search: TextEdit::new(""),
            launcher_selected,
            launcher_context_menu: None,
            delete_confirm_error: None,
            pending_profile_save: None,
            pending_profile_delete: None,
            pending_credential_deletes: HashSet::new(),
            sessions: IndexMap::new(),
            workspace_size: [1280.0, 800.0],
            session_rail_width: SESSION_RAIL_DEFAULT_WIDTH,
            session_rail_drag_saved_width: None,
            rail_hovered_session: None,
            rail_context_menu: None,
            screen: Screen::Launcher,
            overlay: OverlayState::None,
            menu_bar: MenuBarState::default(),
            popup_menu: None,
            appearance: ColorScheme::System,
            record_query_history: true,
            settings_save_error: None,
            settings_load_failed: false,
            status_notice: None,
            worker: None,
            update: UpdateUiState::default(),
            update_bridge: None,
            workspace_states: HashMap::new(),
            workspace_load_errors: HashSet::new(),
            workspace_persist_failed: HashSet::new(),
            latest_workspace_save_req: HashMap::new(),
            latest_settings_save_req: None,
            settings_backup_epoch: 0,
            workspace_autosave: WorkspaceAutosaveTimer::Idle,
            in_memory: false,
            next_session_id: 1,
            next_tab_id: 1,
            next_req_id: 1,
            active_test_req_id: None,
            active_cred_req_id: None,
            fallback_pane: PaneState::new(260.0),
            fallback_edit: TextEdit::new(""),
            fallback_table: TableState::new().key("tb-fallback-table"),
            fallback_tab_drag: TabDragState::new(),
            fallback_diff: DiffState::default(),
            fallback_menu: MenuState::new(),
        }
    }

    pub fn sidebar_search_mut(&mut self) -> &mut TextEdit {
        match self.screen {
            Screen::Workspace(id) => match self.sessions.get_mut(&id) {
                Some(sess) => &mut sess.sidebar_searches[sess.sidebar_tab.index()],
                None => &mut self.fallback_edit,
            },
            Screen::Launcher => &mut self.fallback_edit,
        }
    }

    fn active_table_edit_mut(&mut self, pick: fn(&mut TableTabState) -> &mut TextEdit) -> &mut TextEdit {
        if let Screen::Workspace(sid) = self.screen
            && self.sessions.get(&sid).and_then(SessionState::active_table_tab).is_some()
            && let Some(tab) = self.sessions.get_mut(&sid).and_then(SessionState::active_table_tab_mut)
        {
            return pick(tab);
        }
        &mut self.fallback_edit
    }

    fn active_table_state_mut(&mut self, pick: fn(&mut TableTabState) -> &mut TableState) -> &mut TableState {
        if let Screen::Workspace(sid) = self.screen
            && self.sessions.get(&sid).and_then(SessionState::active_table_tab).is_some()
            && let Some(tab) = self.sessions.get_mut(&sid).and_then(SessionState::active_table_tab_mut)
        {
            return pick(tab);
        }
        &mut self.fallback_table
    }

    pub fn active_filter_input_mut(&mut self) -> &mut TextEdit {
        self.active_table_edit_mut(|tab| &mut tab.filter_input)
    }

    pub fn active_inspector_search_mut(&mut self) -> &mut TextEdit {
        #[derive(Clone, Copy)]
        enum Kind {
            Table,
            Query,
        }
        let found = match self.screen {
            Screen::Workspace(sid) => self.sessions.get(&sid).and_then(|sess| {
                let tab = sess.active_tab()?;
                match &tab.content {
                    TabContent::Table(_) => Some((sid, Kind::Table)),
                    TabContent::Query(_) => Some((sid, Kind::Query)),
                }
            }),
            Screen::Launcher => None,
        };
        match found {
            Some((sid, Kind::Table)) => self
                .sessions
                .get_mut(&sid)
                .and_then(SessionState::active_table_tab_mut)
                .map_or(&mut self.fallback_edit, |t| &mut t.inspector_search),
            Some((sid, Kind::Query)) => self
                .sessions
                .get_mut(&sid)
                .and_then(SessionState::active_query_tab_mut)
                .map_or(&mut self.fallback_edit, |q| &mut q.inspector_search),
            None => &mut self.fallback_edit,
        }
    }

    pub(crate) fn active_query_actions_mut(&mut self) -> &mut MenuState {
        if let Screen::Workspace(sid) = self.screen
            && let Some(tab) = self.sessions.get_mut(&sid).and_then(SessionState::active_query_tab_mut)
        {
            return &mut tab.actions_menu;
        }
        &mut self.fallback_menu
    }

    pub fn active_query_editor_mut(&mut self) -> &mut TextEdit {
        if let Screen::Workspace(sid) = self.screen
            && self.sessions.get(&sid).and_then(SessionState::active_query_tab).is_some()
            && let Some(tab) = self.sessions.get_mut(&sid).and_then(SessionState::active_query_tab_mut)
        {
            return &mut tab.editor;
        }
        &mut self.fallback_edit
    }

    pub fn active_query_result_table(&self) -> &TableState {
        self.active_session()
            .and_then(SessionState::active_query_tab)
            .and_then(QueryTabState::active_result_state)
            .map_or(&self.fallback_table, |r| &r.table)
    }

    pub fn active_query_result_table_mut(&mut self) -> &mut TableState {
        if let Screen::Workspace(sid) = self.screen
            && self
                .sessions
                .get(&sid)
                .and_then(SessionState::active_query_tab)
                .and_then(QueryTabState::active_result_state)
                .is_some()
            && let Some(res) = self
                .sessions
                .get_mut(&sid)
                .and_then(SessionState::active_query_tab_mut)
                .and_then(QueryTabState::active_result_state_mut)
        {
            return &mut res.table;
        }
        &mut self.fallback_table
    }

    pub fn save_query_name_mut(&mut self) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::SaveQuery(m) => &mut m.name,
            _ => &mut self.fallback_edit,
        }
    }

    pub fn save_query_folder_mut(&mut self) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::SaveQuery(m) => &mut m.folder,
            _ => &mut self.fallback_edit,
        }
    }

    pub fn tab_drag_mut(&mut self, sid: SessionId) -> &mut TabDragState {
        match self.sessions.get_mut(&sid) {
            Some(session) => &mut session.tab_drag,
            None => &mut self.fallback_tab_drag,
        }
    }

    pub fn active_data_table(&self) -> &TableState {
        self.active_session()
            .and_then(SessionState::active_table_tab)
            .map_or(&self.fallback_table, |t| &t.data_table)
    }

    pub fn active_data_table_mut(&mut self) -> &mut TableState {
        self.active_table_state_mut(|tab| &mut tab.data_table)
    }

    pub fn active_structure_table(&self) -> &TableState {
        self.active_session()
            .and_then(SessionState::active_table_tab)
            .map_or(&self.fallback_table, |t| &t.structure_table)
    }

    pub fn active_structure_table_mut(&mut self) -> &mut TableState {
        self.active_table_state_mut(|tab| &mut tab.structure_table)
    }

    pub fn active_indexes_table(&self) -> &TableState {
        self.active_session()
            .and_then(SessionState::active_table_tab)
            .map_or(&self.fallback_table, |t| &t.indexes_table)
    }

    pub fn active_indexes_table_mut(&mut self) -> &mut TableState {
        self.active_table_state_mut(|tab| &mut tab.indexes_table)
    }

    pub fn form_field_mut(&mut self, pick: fn(&mut ConnectionFormState) -> &mut TextEdit) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::ConnectionForm(f) => pick(f),
            _ => &mut self.fallback_edit,
        }
    }

    pub fn picker_query_mut(&mut self) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::Picker(p) => &mut p.query,
            _ => &mut self.fallback_edit,
        }
    }

    pub fn import_url_mut(&mut self) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::ImportUrl(m) => &mut m.url,
            _ => &mut self.fallback_edit,
        }
    }

    pub fn prompt_password_mut(&mut self) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::PasswordPrompt(p) => &mut p.password,
            _ => &mut self.fallback_edit,
        }
    }

    pub fn export_table_name_mut(&mut self) -> &mut TextEdit {
        match &mut self.overlay {
            OverlayState::Export(e) => &mut e.table_name,
            _ => &mut self.fallback_edit,
        }
    }

    pub fn inline_cell_edit_mut(&mut self) -> &mut TextEdit {
        let Screen::Workspace(sid) = self.screen else {
            return &mut self.fallback_edit;
        };
        self.sessions
            .get_mut(&sid)
            .and_then(SessionState::active_tab_mut)
            .and_then(WorkspaceTab::editing_cell_mut)
            .and_then(Option::as_mut)
            .map_or(&mut self.fallback_edit, |cell| &mut cell.edit)
    }

    pub fn active_staged_diff(&self) -> &DiffState {
        let Some(tab) = self.active_session().and_then(SessionState::active_tab) else {
            return &self.fallback_diff;
        };
        match &tab.content {
            TabContent::Table(t) => &t.diff_state,
            TabContent::Query(q) => q
                .active_result_if_visible()
                .map_or(&self.fallback_diff, |r| &r.diff_state),
        }
    }

    pub fn active_staged_diff_mut(&mut self) -> &mut DiffState {
        #[derive(Clone, Copy)]
        enum DiffOwner {
            Table,
            Query,
        }
        let owner = match self.screen {
            Screen::Workspace(sid) => self.sessions.get(&sid).and_then(|sess| match &sess.active_tab()?.content {
                TabContent::Table(_) => Some((sid, DiffOwner::Table)),
                TabContent::Query(q) if q.active_result_if_visible().is_some() => Some((sid, DiffOwner::Query)),
                _ => None,
            }),
            Screen::Launcher => None,
        };
        match owner {
            Some((sid, DiffOwner::Table)) => self
                .sessions
                .get_mut(&sid)
                .and_then(SessionState::active_table_tab_mut)
                .map_or(&mut self.fallback_diff, |t| &mut t.diff_state),
            Some((sid, DiffOwner::Query)) => self
                .sessions
                .get_mut(&sid)
                .and_then(SessionState::active_query_tab_mut)
                .and_then(QueryTabState::active_result_if_visible_mut)
                .map_or(&mut self.fallback_diff, |r| &mut r.diff_state),
            None => &mut self.fallback_diff,
        }
    }

    pub(crate) fn split_width(&self) -> f32 {
        let width = self.workspace_size[0];
        if self.sessions.len() > 1 { width - self.clamped_session_rail_width(width) } else { width }
    }

    pub fn sidebar_pane_mut(&mut self, id: SessionId) -> &mut PaneState {
        if let Some(session) = self.sessions.get_mut(&id) {
            &mut session.sidebar_pane
        } else {
            &mut self.fallback_pane
        }
    }

    pub fn inspector_pane_mut(&mut self, id: SessionId) -> &mut PaneState {
        if let Some(session) = self.sessions.get_mut(&id) {
            &mut session.inspector_pane
        } else {
            &mut self.fallback_pane
        }
    }

    pub fn begin_console_drag(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.begin_console_drag();
        }
    }

    pub fn cancel_console_drag(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.cancel_console_drag();
        }
    }

    pub fn finish_console_drag(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.finish_console_drag();
        }
    }

    pub fn set_console_height(&mut self, id: SessionId, height: f32, container_h: f32) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.set_console_height(height, container_h);
        }
    }

    pub fn step_console_height(&mut self, id: SessionId, delta: f32, container_h: f32) {
        if delta.is_finite()
            && let Some(session) = self.sessions.get_mut(&id)
        {
            let next = session.clamped_console_height(container_h) + delta;
            session.set_console_height(next, container_h);
        }
    }

    pub fn reset_console_height(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.reset_console_height();
        }
    }

    pub fn session_rail_max_width(window_w: f32) -> f32 {
        if window_w.is_finite() && window_w > 0.0 {
            (window_w * 0.35)
                .floor()
                .clamp(SESSION_RAIL_MIN_WIDTH, SESSION_RAIL_MAX_WIDTH)
        } else {
            SESSION_RAIL_MAX_WIDTH
        }
    }

    pub fn clamped_session_rail_width(&self, window_w: f32) -> f32 {
        let max_w = Self::session_rail_max_width(window_w);
        if self.session_rail_width.is_finite() {
            self.session_rail_width
                .round()
                .clamp(SESSION_RAIL_MIN_WIDTH, max_w)
        } else {
            SESSION_RAIL_DEFAULT_WIDTH.clamp(SESSION_RAIL_MIN_WIDTH, max_w)
        }
    }

    pub fn begin_session_rail_drag(&mut self) {
        self.session_rail_drag_saved_width = Some(self.session_rail_width);
        self.rail_hovered_session = None;
    }

    pub fn cancel_session_rail_drag(&mut self) {
        if let Some(saved) = self.session_rail_drag_saved_width.take() {
            self.session_rail_width = saved;
        }
    }

    pub fn finish_session_rail_drag(&mut self) {
        let saved = self.session_rail_drag_saved_width.take();
        if saved.is_none_or(|prev| (prev - self.session_rail_width).abs() > f32::EPSILON) {
            self.persist_layout_settings();
        }
    }

    pub fn set_session_rail_width(&mut self, width: f32, window_w: f32) {
        if width.is_finite() {
            let max_w = Self::session_rail_max_width(window_w);
            self.session_rail_width = width.round().clamp(SESSION_RAIL_MIN_WIDTH, max_w);
        }
    }

    pub fn step_session_rail_width(&mut self, delta: f32, window_w: f32) {
        if delta.is_finite() {
            let next = self.clamped_session_rail_width(window_w) + delta;
            self.set_session_rail_width(next, window_w);
            self.persist_layout_settings();
        }
    }

    pub fn reset_session_rail_width(&mut self) {
        self.session_rail_width = SESSION_RAIL_DEFAULT_WIDTH;
        self.session_rail_drag_saved_width = None;
        self.persist_layout_settings();
    }

    pub fn alloc_session_id(&mut self) -> SessionId {
        while self.sessions.contains_key(&SessionId::new(self.next_session_id)) {
            self.next_session_id += 1;
        }
        let id = SessionId::new(self.next_session_id);
        self.next_session_id += 1;
        id
    }

    pub fn alloc_tab_id(&mut self) -> TabId {
        let max_existing = self
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter().map(|t| t.id.get()))
            .max()
            .unwrap_or(0);
        if self.next_tab_id <= max_existing {
            self.next_tab_id = max_existing + 1;
        }
        let id = TabId::new(self.next_tab_id);
        self.next_tab_id += 1;
        id
    }

    pub fn alloc_req_id(&mut self) -> RequestId {
        let id = RequestId::new(self.next_req_id);
        self.next_req_id += 1;
        id
    }

    pub fn active_session(&self) -> Option<&SessionState> {
        match self.screen {
            Screen::Workspace(id) => self.sessions.get(&id),
            Screen::Launcher => None,
        }
    }

    pub fn active_session_mut(&mut self) -> Option<&mut SessionState> {
        match self.screen {
            Screen::Workspace(id) => self.sessions.get_mut(&id),
            Screen::Launcher => None,
        }
    }

    pub fn filtered_connections(&self) -> Vec<&ConnectionProfile> {
        let q = self.launcher_search.text.trim().to_ascii_lowercase();
        self.connections
            .iter()
            .filter(|c| self.env_filter.is_none_or(|env| c.env == env))
            .filter(|c| connection_matches_search(c, &q))
            .collect()
    }

    fn current_store_data(&self) -> StoreData {
        StoreData {
            version: tb_core::storage::STORE_SCHEMA_VERSION,
            folders: self.folders.clone(),
            connections: self.connections.clone(),
        }
    }

    fn save_store_data(&self, data: &StoreData) -> Result<(), StorageError> {
        if !self.persist_enabled {
            return Ok(());
        }
        if self.store_load_error.is_some() {
            return Err(StorageError::Io(
                "connection store could not be loaded; retry loading or back up the existing file first"
                    .to_owned(),
            ));
        }
        ConnectionStore::at(self.store_path.clone()).save(data)
    }

    pub fn persist_connections(&self) -> Result<(), StorageError> {
        self.save_store_data(&self.current_store_data())
    }

    pub fn load_connections_from(&mut self, path: PathBuf) {
        self.store_path = path.clone();
        self.apply_connections_load(ConnectionStore::at(path).load());
    }

    pub fn retry_load_connections(&mut self) {
        let result = if self.persist_enabled {
            ConnectionStore::at(self.store_path.clone()).load()
        } else {
            match ConnectionStore::open_default() {
                Ok(store) => {
                    self.store_path = store.path().to_path_buf();
                    self.persist_enabled = true;
                    store.load()
                }
                Err(err) => Err(err),
            }
        };
        let ok = result.is_ok();
        self.apply_connections_load(result);
        if ok {
            self.set_notice("Loaded connections from disk", false);
        }
    }

    fn clear_filters_if_no_connections(&mut self) {
        if self.connections.is_empty() {
            self.env_filter = None;
            self.launcher_search.clear();
        }
    }

    pub fn backup_and_reset_connection_store(&mut self) {
        if !self.persist_enabled {
            return;
        }
        match ConnectionStore::at(self.store_path.clone()).backup_and_reset() {
            Ok(backup_path) => {
                self.connections.clear();
                self.clear_filters_if_no_connections();
                self.folders.clear();
                self.launcher_selected = None;
                self.store_load_error = None;
                let msg = match backup_path {
                    Some(path) => format!(
                        "Backed up unreadable connections file to {} and created a fresh store",
                        path.display()
                    ),
                    None => "Initialized a fresh connections store".to_owned(),
                };
                self.set_notice(msg, false);
            }
            Err(err) => {
                let msg = format!(
                    "Failed to reset connections store ({err}). Existing file was preserved on disk."
                );
                self.store_load_error = Some(msg.clone());
                self.set_notice(msg, true);
            }
        }
    }

    fn apply_connections_load(&mut self, result: Result<StoreData, StorageError>) {
        match result {
            Ok(mut data) => {
                data.sort(self.sort_order);
                self.connections = data.connections;
                self.clear_filters_if_no_connections();
                self.folders = data.folders;
                self.launcher_selected = self.connections.first().map(|c| c.id);
                let had_error = self.store_load_error.take().is_some();
                if had_error
                    && self.status_notice.as_ref().is_some_and(|n| {
                        n.is_error
                            && (n.message.starts_with("Failed to load connections")
                                || n.message.starts_with("Failed to locate connections")
                                || n.message.starts_with("Failed to reset connections"))
                    })
                {
                    self.status_notice = None;
                }
            }
            Err(err) => {
                self.connections.clear();
                self.folders.clear();
                self.launcher_selected = None;
                let msg = if self.persist_enabled {
                    format!(
                        "Failed to load connections from {} ({err}). Existing file has been preserved on disk.",
                        self.store_path.display()
                    )
                } else {
                    format!("Failed to locate connections store ({err}). Persistence is disabled.")
                };
                self.store_load_error = Some(msg.clone());
                self.set_notice(msg, true);
            }
        }
    }

    pub fn sort_connections(&mut self, order: SortOrder) {
        self.sort_order = order;
        let mut data = StoreData {
            version: tb_core::storage::STORE_SCHEMA_VERSION,
            folders: std::mem::take(&mut self.folders),
            connections: std::mem::take(&mut self.connections),
        };
        data.sort(order);
        self.folders = data.folders;
        self.connections = data.connections;
    }

    fn insert_session(&mut self, mut session: SessionState) {
        let index = if let Some((index, _, old)) = self.sessions.get_full(&session.id) {
            session.copy_pane_layout(old);
            if old.profile.id == session.profile.id {
                if session.saved_queries.is_empty() {
                    session.saved_queries = old.saved_queries.clone();
                }
                if session.query_history.is_empty() {
                    session.query_history = old.query_history.clone();
                }
            }
            index
        } else {
            self.sessions.values()
                .rposition(|other| other.profile.id == session.profile.id)
                .map_or(self.sessions.len(), |last| last + 1)
        };
        self.sessions.shift_insert(index, session.id, session);
    }

    pub fn sessions_for_connection(&self, id: ConnectionId) -> impl Iterator<Item = SessionId> + '_ {
        self.sessions.values().filter(move |s| s.profile.id == id).map(|s| s.id)
    }

    pub fn find_session_for_connection_and_database(
        &self,
        connection_id: ConnectionId,
        database: &str,
    ) -> Option<SessionId> {
        self.sessions.values()
            .find(|s| s.profile.id == connection_id && s.current_database_name() == Some(database))
            .map(|s| s.id)
    }

    pub fn find_session_for_connection(&self, connection_id: ConnectionId) -> Option<SessionId> {
        let default_db = self
            .connections
            .iter()
            .find(|c| c.id == connection_id)
            .and_then(|c| c.database.as_deref());
        if let Some(db) = default_db
            && let Some(sid) = self.find_session_for_connection_and_database(connection_id, db)
        {
            return Some(sid);
        }
        if let Screen::Workspace(active_sid) = self.screen
            && self
                .sessions
                .get(&active_sid)
                .is_some_and(|s| s.profile.id == connection_id)
        {
            return Some(active_sid);
        }
        self.sessions_for_connection(connection_id).next()
    }

    fn sync_pane_layout(&mut self, from_sid: Option<SessionId>, to_sid: SessionId) {
        let Some(src_sid) = from_sid.filter(|&id| id != to_sid) else {
            return;
        };
        if let [Some(src), Some(dst)] = self.sessions.get_disjoint_mut([&src_sid, &to_sid]) {
            dst.copy_pane_layout(src);
        }
    }

    fn workspace_state_store(&self) -> Option<WorkspaceStateStore> {
        self.persist_enabled
            .then(|| self.workspace_state_dir.clone().map(WorkspaceStateStore::at))
            .flatten()
    }

    fn load_connection_workspace_state(
        &mut self,
        connection_id: ConnectionId,
        connection_name: &str,
    ) -> ConnectionWorkspaceState {
        if let Some(cached) = self.workspace_states.get(&connection_id) {
            return cached.clone();
        }
        let Some(store) = self.workspace_state_store() else {
            return ConnectionWorkspaceState::default();
        };
        match store.load(connection_id) {
            Ok(state) => {
                self.workspace_load_errors.remove(&connection_id);
                self.workspace_states.insert(connection_id, state.clone());
                state
            }
            Err(err) => {
                let path = store.path_for(connection_id);
                self.workspace_load_errors.insert(connection_id);
                self.set_notice(
                    format!(
                        "Failed to load saved queries for \"{connection_name}\" from {} ({err}). Existing file was preserved.",
                        path.display()
                    ),
                    true,
                );
                ConnectionWorkspaceState::default()
            }
        }
    }

    fn restore_session_workspace_state(&mut self, session_id: SessionId) {
        let Some((conn_id, conn_name, engine, target_db, has_queries)) = self.sessions.get(&session_id).map(|s| {
            (
                s.profile.id,
                s.profile.name.clone(),
                s.profile.engine,
                s.current_database_name().map(str::to_owned),
                s.has_query_tabs(),
            )
        }) else {
            return;
        };
        let Some(scope) = workspace_scope_key(engine, target_db.as_deref()) else {
            return;
        };
        let conn_state = self.load_connection_workspace_state(conn_id, &conn_name);
        if has_queries {
            if let Some(session) = self.sessions.get_mut(&session_id) {
                session.workspace_scope = Some(scope);
            }
            return;
        }
        let saved = conn_state.database(&scope).cloned();
        let tab_ids: Vec<TabId> = saved
            .as_ref()
            .map(|db| db.query_tabs.iter().map(|_| self.alloc_tab_id()).collect())
            .unwrap_or_default();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        session.workspace_scope = Some(scope);
        session.workspace_dirty = false;
        if let Some(saved) = saved
            && !saved.query_tabs.is_empty()
        {
            for (&tab_id, tab) in tab_ids.iter().zip(saved.query_tabs) {
                session.tabs.push(WorkspaceTab::from_persisted_query(tab_id, tab));
            }
            let active_idx = saved
                .active_query_index
                .filter(|&i| i < tab_ids.len())
                .unwrap_or(tab_ids.len() - 1);
            session.active_tab = Some(tab_ids[active_idx]);
            session.query_seq = next_query_seq_for_tabs(&session.tabs, session.query_seq);
        }
    }

    pub fn flush_session_workspace_state(&mut self, session_id: SessionId) {
        let _flushed = self.flush_session_workspace_state_inner(session_id, false);
    }

    fn flush_session_workspace_state_inner(&mut self, session_id: SessionId, force_sync: bool) -> bool {
        let Some((scope, conn_id, conn_name, snapshot)) = self.sessions.get_mut(&session_id).and_then(|session| {
            let scope = if let Some(scope) = session.workspace_scope.clone() {
                scope
            } else if session.has_query_tabs()
                && let Some(scope) =
                    workspace_scope_key(session.profile.engine, session.current_database_name())
            {
                session.workspace_scope = Some(scope.clone());
                scope
            } else {
                session.workspace_dirty = false;
                return None;
            };
            Some((
                scope,
                session.profile.id,
                session.profile.name.clone(),
                session.workspace_query_snapshot(),
            ))
        }) else {
            return false;
        };
        if self.workspace_state_store().is_some()
            && !self.workspace_states.contains_key(&conn_id)
            && !self.workspace_load_errors.contains(&conn_id)
        {
            drop(self.load_connection_workspace_state(conn_id, &conn_name));
        }
        let mut next_state = self.workspace_states.get(&conn_id).cloned().unwrap_or_default();
        let changed = next_state.set_database(scope, snapshot);
        let retry_needed = self.workspace_persist_failed.contains(&conn_id);
        if !changed && !retry_needed {
            if let Some(session) = self.sessions.get_mut(&session_id) {
                session.workspace_dirty = false;
            }
            return false;
        }
        let store_dir = (!self.workspace_load_errors.contains(&conn_id) && self.persist_enabled)
            .then(|| self.workspace_state_dir.clone())
            .flatten();
        let Some(dir) = store_dir else {
            self.workspace_states.insert(conn_id, next_state);
            if let Some(session) = self.sessions.get_mut(&session_id) {
                session.workspace_dirty = false;
            }
            return false;
        };
        if !force_sync && self.worker.is_some() {
            let req_id = self.alloc_req_id();
            let sent = self.worker.as_ref().is_some_and(|worker| {
                worker.try_send(WorkerCmd::SaveWorkspaceState {
                    req_id,
                    dir: dir.clone(),
                    connection_id: conn_id,
                    connection_name: conn_name.clone(),
                    session_id,
                    state: next_state.clone(),
                })
            });
            if sent {
                self.workspace_states.insert(conn_id, next_state);
                self.latest_workspace_save_req.insert(conn_id, req_id);
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    session.workspace_dirty = false;
                }
                return true;
            }
        }
        match WorkspaceStateStore::at(dir).save(conn_id, &next_state) {
            Ok(()) => {
                self.workspace_states.insert(conn_id, next_state);
                self.workspace_persist_failed.remove(&conn_id);
                self.latest_workspace_save_req.remove(&conn_id);
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    session.workspace_dirty = false;
                }
            }
            Err(err) => {
                self.workspace_states.insert(conn_id, next_state);
                self.workspace_persist_failed.insert(conn_id);
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    session.workspace_dirty = true;
                }
                self.set_notice(
                    format!("Failed to autosave queries for \"{conn_name}\": {err}"),
                    true,
                );
            }
        }
        true
    }

    fn flush_cached_workspace_state(&mut self, conn_id: ConnectionId, force_sync: bool) {
        if self.workspace_load_errors.contains(&conn_id) || !self.persist_enabled {
            return;
        }
        let Some(dir) = self.workspace_state_dir.clone() else {
            return;
        };
        let Some(state) = self.workspace_states.get(&conn_id).cloned() else {
            return;
        };
        let conn_name = self
            .connections
            .iter()
            .find(|c| c.id == conn_id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| conn_id.to_string());
        if !force_sync && self.worker.is_some() {
            let req_id = self.alloc_req_id();
            let sent = self.worker.as_ref().is_some_and(|worker| {
                worker.try_send(WorkerCmd::SaveWorkspaceState {
                    req_id,
                    dir: dir.clone(),
                    connection_id: conn_id,
                    connection_name: conn_name.clone(),
                    session_id: SessionId::new(0),
                    state: state.clone(),
                })
            });
            if sent {
                self.latest_workspace_save_req.insert(conn_id, req_id);
                return;
            }
        }
        match WorkspaceStateStore::at(dir).save(conn_id, &state) {
            Ok(()) => {
                self.workspace_persist_failed.remove(&conn_id);
                self.latest_workspace_save_req.remove(&conn_id);
            }
            Err(err) => {
                self.workspace_persist_failed.insert(conn_id);
                self.set_notice(
                    format!("Failed to autosave queries for \"{conn_name}\": {err}"),
                    true,
                );
            }
        }
    }

    fn flush_all_workspace_states_pass(&mut self, force_sync: bool) {
        let session_ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        let mut attempted_conns = HashSet::new();
        for sid in session_ids {
            let Some(conn_id) = self.sessions.get(&sid).map(|s| s.profile.id) else {
                continue;
            };
            if force_sync && !self.workspace_load_errors.contains(&conn_id) {
                self.workspace_persist_failed.insert(conn_id);
            }
            if self.flush_session_workspace_state_inner(sid, force_sync) {
                attempted_conns.insert(conn_id);
            }
        }
        let mut cached_conns: Vec<ConnectionId> = self
            .workspace_persist_failed
            .iter()
            .copied()
            .filter(|id| !attempted_conns.contains(id))
            .collect();
        if force_sync {
            for &id in self.latest_workspace_save_req.keys() {
                if !attempted_conns.contains(&id) && !cached_conns.contains(&id) {
                    cached_conns.push(id);
                }
            }
        }
        for conn_id in cached_conns {
            self.flush_cached_workspace_state(conn_id, force_sync);
        }
    }

    fn reconcile_persistence_events(&mut self) {
        let Some(events) = self.worker.as_ref().map(WorkerBridge::drain_persistence_events) else {
            return;
        };
        for event in events {
            match event {
                WorkerEvent::SettingsSaved { req_id, result } => {
                    self.handle_settings_saved(req_id, result);
                }
                WorkerEvent::WorkspaceStateSaved {
                    req_id,
                    connection_id,
                    connection_name,
                    session_id,
                    result,
                } => {
                    self.handle_workspace_state_saved(req_id, connection_id, connection_name, session_id, result);
                }
                _ => {}
            }
        }
    }

    pub fn flush_all_workspace_states(&mut self) {
        let mut flush_failed = false;
        if self.worker.is_some() {
            if self.worker.as_ref().is_some_and(WorkerBridge::flush_file_writes) {
                self.reconcile_persistence_events();
            } else {
                flush_failed = true;
            }
        }
        self.flush_all_workspace_states_pass(flush_failed);
        self.workspace_autosave = WorkspaceAutosaveTimer::Idle;
        if !flush_failed && self.worker.is_some() {
            if self.worker.as_ref().is_some_and(WorkerBridge::flush_file_writes) {
                self.reconcile_persistence_events();
            } else {
                flush_failed = true;
                self.flush_all_workspace_states_pass(true);
            }
        }
        if flush_failed && self.latest_settings_save_req.take().is_some() {
            self.persist_settings_sync();
        }
    }

    fn flush_dirty_workspace_states(&mut self) {
        let dirty_ids: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|s| s.workspace_dirty)
            .map(|s| s.id)
            .collect();
        for sid in dirty_ids {
            self.flush_session_workspace_state(sid);
        }
        self.workspace_autosave = WorkspaceAutosaveTimer::Idle;
    }

    pub fn on_active_query_text_changed(&mut self, tx: &mut Tx) {
        if let Screen::Workspace(sid) = self.screen
            && let Some(session) = self.sessions.get_mut(&sid)
        {
            session.workspace_dirty = true;
            self.workspace_autosave = WorkspaceAutosaveTimer::Running {
                due: tx.clock() + WORKSPACE_AUTOSAVE_DEBOUNCE_SECS,
            };
            tx.wake_after(Duration::from_secs_f64(WORKSPACE_AUTOSAVE_DEBOUNCE_SECS));
        }
    }

    fn schedule_active_session_workspace_autosave_pending(&mut self) {
        if let Screen::Workspace(sid) = self.screen
            && let Some(session) = self.sessions.get_mut(&sid)
        {
            session.workspace_dirty = true;
            self.workspace_autosave = WorkspaceAutosaveTimer::Pending;
        }
    }

    fn tick_workspace_autosave(&mut self, now: f64, tx: &mut Tx) -> bool {
        match self.workspace_autosave {
            WorkspaceAutosaveTimer::Idle => false,
            WorkspaceAutosaveTimer::Pending => {
                self.workspace_autosave = WorkspaceAutosaveTimer::Running {
                    due: now + WORKSPACE_AUTOSAVE_DEBOUNCE_SECS,
                };
                tx.wake_after(Duration::from_secs_f64(WORKSPACE_AUTOSAVE_DEBOUNCE_SECS));
                false
            }
            WorkspaceAutosaveTimer::Running { due } => {
                if now + 1e-3 >= due {
                    let had_notice = self.status_notice.is_some();
                    self.flush_dirty_workspace_states();
                    self.status_notice.is_some() != had_notice
                } else {
                    tx.wake_after(Duration::from_secs_f64((due - now).max(0.0)));
                    false
                }
            }
        }
    }

    pub fn show_launcher(&mut self, tx: &mut Tx) {
        if let Screen::Workspace(sid) = self.screen {
            self.flush_session_workspace_state(sid);
        }
        self.overlay = OverlayState::None;
        self.screen = Screen::Launcher;
        self.sync_window_title(tx);
    }

    pub fn switch_to_session(&mut self, session_id: SessionId, tx: &mut Tx) {
        if !self.sessions.contains_key(&session_id) {
            return;
        }
        let prev_sid = match self.screen {
            Screen::Workspace(id) => Some(id),
            Screen::Launcher => None,
        };
        if let Some(prev) = prev_sid
            && prev != session_id
        {
            self.flush_session_workspace_state(prev);
        }
        self.sync_pane_layout(prev_sid, session_id);
        self.rail_context_menu = None;
        self.rail_hovered_session = None;
        self.screen = Screen::Workspace(session_id);
        self.sync_window_title(tx);
    }

    pub fn open_new_connection_form(&mut self, tx: &mut Tx) {
        self.launcher_context_menu = None;
        let mut form = ConnectionFormState::new_blank();
        if self.screen == Screen::Launcher
            && let Some(env) = self.env_filter
        {
            form.env = env;
            form.color = env.default_color();
        }
        self.overlay = OverlayState::ConnectionForm(Box::new(form));
        tx.focus_when_shown("form-name", true);
    }

    pub fn set_form_engine(&mut self, engine: DbEngine) {
        if let OverlayState::ConnectionForm(ref mut form) = self.overlay {
            form.set_engine(engine);
        }
    }

    pub fn browse_sqlite_file(&mut self, tx: &mut Tx) {
        let mut options = FileDialogOptions {
            title: "Choose SQLite Database File".to_owned(),
            confirm_label: Some("Open".to_owned()),
            ..Default::default()
        }
        .filter("SQLite Database", &["db", "sqlite", "sqlite3", "db3"]);
        if let OverlayState::ConnectionForm(ref form) = self.overlay {
            let trimmed = form.file_path.text.trim();
            if !trimmed.is_empty() && trimmed != ":memory:" {
                let path = PathBuf::from(trimmed);
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    options.directory = Some(parent.to_path_buf());
                }
            }
        }
        tx.open_file(options, |s: &mut Self, result, _| match result {
            Ok(Some(path)) => {
                if let OverlayState::ConnectionForm(ref mut form) = s.overlay {
                    let path_str = path.to_string_lossy().into_owned();
                    form.file_path = TextEdit::new(&path_str);
                    if form.name.text.trim().is_empty()
                        && let Some(stem) = path.file_stem().and_then(|st| st.to_str())
                        && !stem.trim().is_empty()
                    {
                        form.name = TextEdit::new(stem);
                    }
                    form.validation_error = None;
                    form.field_error = None;
                    form.test_status = TestStatus::Idle;
                }
            }
            Ok(None) => {}
            Err(err) => {
                s.set_notice(format!("File dialog failed: {err}"), true);
            }
        });
    }

    pub fn open_edit_connection_form(&mut self, connection_id: ConnectionId, tx: &mut Tx) {
        let Some(profile) = self.connections.iter().find(|c| c.id == connection_id).cloned() else {
            return;
        };
        self.launcher_context_menu = None;
        let load_cred = profile.password_mode == PasswordMode::Keychain && self.worker.is_some();
        let form = ConnectionFormState::from_profile(&profile, load_cred);
        self.overlay = OverlayState::ConnectionForm(Box::new(form));
        if load_cred && self.worker.is_some() {
            let req_id = self.alloc_req_id();
            self.active_cred_req_id = Some(req_id);
            if let Some(worker) = &self.worker {
                worker.send(WorkerCmd::LoadCredentialForEdit {
                    req_id,
                    connection_id,
                    service: profile.credential_service(),
                });
            }
        }
        tx.focus_when_shown("form-name", true);
    }

    pub fn open_import_url_dialog(&mut self, tx: &mut Tx) {
        self.launcher_context_menu = None;
        self.overlay = OverlayState::ImportUrl(ImportUrlState {
            url: TextEdit::new(""),
            error: None,
        });
        tx.focus_when_shown("import-url-input", true);
    }

    pub fn open_delete_confirm(&mut self, id: ConnectionId) {
        self.launcher_context_menu = None;
        self.delete_confirm_error = None;
        self.overlay = OverlayState::DeleteConfirm(id);
    }

    pub fn close_delete_confirm(&mut self) {
        self.delete_confirm_error = None;
        self.overlay = OverlayState::None;
    }

    pub fn dismiss_connection_form(&mut self) {
        if let Some(ref mut pending) = self.pending_profile_save
            && let OverlayState::ConnectionForm(ref form) = self.overlay
            && form.saving_req_id == Some(pending.req_id)
        {
            pending.cancelled = true;
        }
        self.overlay = OverlayState::None;
    }

    pub fn save_connection_form(&mut self, connect_after: bool, tx: &mut Tx) {
        if self.pending_profile_save.is_some() || self.pending_profile_delete.is_some() {
            return;
        }

        let (profile, previous_profile, secret, password_touched, is_new) = {
            let OverlayState::ConnectionForm(ref mut form) = self.overlay else {
                return;
            };
            if form.saving_req_id.is_some() {
                return;
            }
            let existing = form
                .editing_id
                .and_then(|id| self.connections.iter().find(|c| c.id == id));
            let Some(profile) = form.validated_profile(existing, tx) else { return };
            (
                profile,
                existing.cloned(),
                form.password.text.clone(),
                form.password_touched,
                form.editing_id.is_none(),
            )
        };

        let previous_folders = self.folders.clone();
        let mut next_store = self.current_store_data();
        next_store.upsert(profile.clone());
        next_store.sort(self.sort_order);

        if let Err(err) = self.save_store_data(&next_store) {
            let msg = format!("Failed to save connection profile: {err}");
            if let OverlayState::ConnectionForm(ref mut form) = self.overlay {
                form.validation_error = Some(msg.clone());
            }
            self.set_notice(msg, true);
            return;
        }

        let switched_from_keychain = previous_profile
            .as_ref()
            .is_some_and(|p| p.password_mode == PasswordMode::Keychain);
        let needs_cleanup = self.pending_credential_deletes.contains(&profile.id);

        enum CredMutation {
            SaveSecret(String),
            DeleteSecret,
        }

        let cred_mutation = if self.worker.is_some() {
            match profile.password_mode {
                PasswordMode::Keychain if !secret.is_empty() => {
                    Some(CredMutation::SaveSecret(secret.clone()))
                }
                PasswordMode::Keychain if (password_touched && !is_new) || needs_cleanup => {
                    Some(CredMutation::DeleteSecret)
                }
                PasswordMode::None | PasswordMode::AskEveryTime
                    if switched_from_keychain || needs_cleanup =>
                {
                    Some(CredMutation::DeleteSecret)
                }
                _ => None,
            }
        } else {
            None
        };
        let password_mutated = password_touched
            || switched_from_keychain != (profile.password_mode == PasswordMode::Keychain);

        if let Some(mutation) = cred_mutation {
            let deleting_credential = matches!(mutation, CredMutation::DeleteSecret);
            let req_id = self.alloc_req_id();
            if let OverlayState::ConnectionForm(ref mut form) = self.overlay {
                form.saving_req_id = Some(req_id);
                form.validation_error = None;
            }
            let service = profile.credential_service();
            let account = profile.user.clone();
            let connection_id = profile.id;
            self.pending_profile_save = Some(PendingProfileSave {
                req_id,
                profile,
                previous_profile,
                previous_folders,
                next_store,
                connect_after,
                password_mutated,
                deleting_credential,
                cancelled: false,
            });
            if let Some(worker) = &self.worker {
                match mutation {
                    CredMutation::SaveSecret(secret_val) => {
                        worker.send(WorkerCmd::SaveCredential {
                            req_id,
                            connection_id,
                            service,
                            account,
                            secret: secret_val,
                        });
                    }
                    CredMutation::DeleteSecret => {
                        worker.send(WorkerCmd::DeleteCredential {
                            req_id,
                            connection_id,
                            service,
                        });
                    }
                }
            }
            return;
        }

        let pending = PendingProfileSave {
            req_id: RequestId::new(0),
            profile: profile.clone(),
            previous_profile,
            previous_folders,
            next_store,
            connect_after,
            password_mutated,
            deleting_credential: false,
            cancelled: false,
        };
        let explicit_pw = if matches!(
            profile.password_mode,
            PasswordMode::Keychain | PasswordMode::AskEveryTime | PasswordMode::None
        ) {
            None
        } else {
            (!secret.is_empty()).then_some(secret)
        };
        self.finish_profile_save(pending, explicit_pw, tx);
    }

    fn merge_recent_timestamps(&self, target: &mut StoreData) -> bool {
        let mut merged = false;
        for conn in &mut target.connections {
            if let Some(existing) = self.connections.iter().find(|c| c.id == conn.id)
                && existing.last_connected_at > conn.last_connected_at
            {
                conn.last_connected_at = existing.last_connected_at;
                merged = true;
            }
        }
        merged
    }

    fn persist_merged_recent_if_needed(&mut self, merged_recent: bool) {
        if merged_recent
            && self.store_load_error.is_none()
            && let Err(err) = self.persist_connections()
        {
            self.set_notice(
                format!("Updated profile, but failed to update connection metadata on disk: {err}"),
                true,
            );
        }
    }

    fn focus_dirty_table_tab(&mut self, session_id: SessionId, tab_id: TabId, tx: &mut Tx) {
        self.screen = Screen::Workspace(session_id);
        if let Some(session) = self.sessions.get_mut(&session_id) {
            let engine = session.profile.engine;
            session.active_tab = Some(tab_id);
            let target = session
                .tabs
                .iter()
                .find(|t| t.id == tab_id)
                .and_then(WorkspaceTab::schema_and_name)
                .map(|(s, n)| (s.to_owned(), n.to_owned()));
            if let Some(wtab) = session.tab_mut(tab_id) {
                match &mut wtab.content {
                    TabContent::Table(tab) => {
                        tab.diff_drawer_open = true;
                    }
                    TabContent::Query(q) => {
                        if let Some(dirty_idx) = q.first_dirty_result_idx() {
                            q.active_result = dirty_idx;
                            q.show_explain = false;
                            if let Some(res) = q.results.get_mut(dirty_idx) {
                                res.rebuild_diff_state(engine);
                                res.diff_drawer_open = true;
                            }
                        }
                    }
                }
            }
            if let Some(obj) = target
                && let ConnectionState::Connected(ref mut data) = session.status
            {
                data.selected_object = Some(obj);
            }
        }
        self.sync_window_title(tx);
    }

    fn apply_saved_profile_to_state(
        &mut self,
        profile: &ConnectionProfile,
        mut next_store: StoreData,
        password_mutated: bool,
    ) -> (bool, bool) {
        let merged_recent = self.merge_recent_timestamps(&mut next_store);
        self.folders = next_store.folders;
        self.connections = next_store.connections;
        self.launcher_selected = Some(profile.id);
        if self.env_filter.is_some_and(|env| env != profile.env) {
            self.env_filter = None;
        }
        let search_q = self.launcher_search.text.trim().to_ascii_lowercase();
        if !connection_matches_search(profile, &search_q) {
            self.launcher_search = TextEdit::new("");
        }

        let mut any_out_of_sync = false;
        for session in self.sessions.values_mut() {
            if session.profile.id == profile.id {
                let requires_fresh = session.profile.connection_target_changed(profile)
                    || session.profile.safety_context_changed(profile)
                    || password_mutated;
                if requires_fresh {
                    session.profile_out_of_sync = true;
                    any_out_of_sync = true;
                } else {
                    session.profile.name = profile.name.clone();
                    session.profile.folder = profile.folder.clone();
                    session.profile.color = profile.color;
                    if session.profile_out_of_sync {
                        any_out_of_sync = true;
                    }
                    if let Some(worker) = &self.worker {
                        worker.send(WorkerCmd::UpdateSessionMetadata {
                            session_id: session.id,
                            name: profile.name.clone(),
                            folder: profile.folder.clone(),
                            color: profile.color,
                        });
                    }
                }
            }
        }
        (merged_recent, any_out_of_sync)
    }

    fn finish_profile_save(
        &mut self,
        pending: PendingProfileSave,
        explicit_pw: Option<String>,
        tx: &mut Tx,
    ) {
        let (merged_recent, any_out_of_sync) = self.apply_saved_profile_to_state(
            &pending.profile,
            pending.next_store,
            pending.password_mutated,
        );
        self.overlay = OverlayState::None;
        if pending.connect_after {
            let pw = if pending.profile.password_mode == PasswordMode::Keychain {
                None
            } else {
                explicit_pw
            };
            let existing_sid = self
                .active_session()
                .filter(|s| s.profile.id == pending.profile.id)
                .map(|s| s.id)
                .or_else(|| self.find_session_for_connection(pending.profile.id));
            if let Some(existing_sid) = existing_sid {
                let needs_fresh = self.sessions.get(&existing_sid).is_some_and(|session| {
                    session.profile_out_of_sync
                        || session.profile.connection_target_changed(&pending.profile)
                        || session.profile.safety_context_changed(&pending.profile)
                        || pending.password_mutated
                });
                if needs_fresh {
                    if let Some(dirty_tab_id) = self
                        .sessions
                        .get(&existing_sid)
                        .and_then(SessionState::first_dirty_table_tab_id)
                    {
                        self.focus_dirty_table_tab(existing_sid, dirty_tab_id, tx);
                        self.set_notice(
                            "Saved profile changes. Commit or discard staged edits before connecting to the updated target.",
                            true,
                        );
                    } else {
                        self.apply_updated_profile_to_session(existing_sid, pw, tx);
                    }
                } else {
                    self.switch_to_session(existing_sid, tx);
                    let should_reconnect = self.worker.is_some()
                        && self.sessions.get(&existing_sid).is_some_and(|sess| {
                            matches!(
                                sess.status,
                                ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
                            )
                        });
                    if should_reconnect {
                        if let Some(explicit) = pw {
                            self.apply_updated_profile_to_session(existing_sid, Some(explicit), tx);
                        } else {
                            self.reconnect_session(existing_sid, tx);
                        }
                    }
                }
            } else {
                self.start_connection_inner(pending.profile.id, pw, None, false, tx);
            }
        } else if any_out_of_sync {
            self.set_notice(
                format!(
                    "Saved connection \"{}\". Reconnect the active session to apply updated settings.",
                    pending.profile.name
                ),
                false,
            );
        } else {
            self.set_notice(format!("Saved connection \"{}\"", pending.profile.name), false);
        }
        self.persist_merged_recent_if_needed(merged_recent);
    }

    pub fn test_connection_form(&mut self, tx: &mut Tx) {
        let req_id = self.alloc_req_id();
        let OverlayState::ConnectionForm(ref mut form) = self.overlay else {
            return;
        };
        let existing = form
            .editing_id
            .and_then(|id| self.connections.iter().find(|c| c.id == id));
        let Some(profile) = form.validated_profile(existing, tx) else { return };
        form.validation_error = None;
        form.test_status = TestStatus::Testing(req_id);
        self.active_test_req_id = Some(req_id);
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::TestConnection {
                req_id,
                profile,
                password_override: form.test_password_override(),
            });
        }
    }

    pub fn submit_import_url(&mut self, tx: &mut Tx) {
        let OverlayState::ImportUrl(ref mut modal) = self.overlay else {
            return;
        };
        let (profile, secret) = match ConnectionProfile::from_url(&modal.url.text) {
            Ok(res) => res,
            Err(err) => {
                modal.error = Some(err.to_string());
                return;
            }
        };
        let mut form = ConnectionFormState::from_profile(&profile, false);
        form.editing_id = None;
        if let Some(pw) = secret {
            form.password = TextEdit::new(&pw);
            form.password_touched = true;
        }
        self.overlay = OverlayState::ConnectionForm(Box::new(form));
        tx.focus_when_shown("form-name", true);
    }

    pub fn duplicate_connection(&mut self, id: ConnectionId) {
        self.launcher_context_menu = None;
        if self.pending_profile_save.is_some() || self.pending_profile_delete.is_some() {
            return;
        }
        let mut next_store = self.current_store_data();
        let Some(copy) = next_store.duplicate(id) else {
            return;
        };
        if let Err(err) = self.save_store_data(&next_store) {
            self.set_notice(format!("Failed to save duplicated connection: {err}"), true);
            return;
        }
        self.folders = next_store.folders;
        self.connections = next_store.connections;
        self.launcher_selected = Some(copy.id);
        self.set_notice(format!("Duplicated as \"{}\"", copy.name), false);
    }

    pub fn copy_connection_url(&mut self, id: ConnectionId, tx: &mut Tx) {
        let Some(profile) = self.connections.iter().find(|c| c.id == id) else {
            return;
        };
        let url = profile.to_url(true);
        tx.copy(url);
        self.launcher_context_menu = None;
        self.set_notice("Copied connection URL (password masked)", false);
    }

    pub fn delete_connection(&mut self, id: ConnectionId) {
        self.launcher_context_menu = None;
        if self.pending_profile_delete.is_some() || self.pending_profile_save.is_some() {
            return;
        }
        let Some(previous_profile) = self.connections.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        let previous_folders = self.folders.clone();
        let mut next_store = self.current_store_data();
        if !next_store.delete(id) {
            return;
        }

        if let Err(err) = self.save_store_data(&next_store) {
            let msg = format!("Failed to save connection removal: {err}");
            self.delete_confirm_error = Some(msg.clone());
            self.set_notice(msg, true);
            return;
        }

        if (previous_profile.password_mode == PasswordMode::Keychain
            || self.pending_credential_deletes.contains(&id))
            && self.worker.is_some()
        {
            let req_id = self.alloc_req_id();
            let service = previous_profile.credential_service();
            self.delete_confirm_error = None;
            self.pending_profile_delete = Some(PendingProfileDelete {
                req_id,
                connection_id: id,
                connection_name: previous_profile.name.clone(),
                previous_profile,
                previous_folders,
                next_store,
            });
            if let Some(worker) = &self.worker {
                worker.send(WorkerCmd::DeleteCredential {
                    req_id,
                    connection_id: id,
                    service,
                });
            }
            return;
        }

        let name = previous_profile.name;
        self.finish_profile_delete(id, &name, next_store, true);
    }

    fn finish_profile_delete(
        &mut self,
        id: ConnectionId,
        name: &str,
        mut next_store: StoreData,
        persist_recent: bool,
    ) {
        let merged_recent = self.merge_recent_timestamps(&mut next_store);
        self.folders = next_store.folders;
        self.connections = next_store.connections;
        self.clear_filters_if_no_connections();
        if self.launcher_selected == Some(id) {
            self.launcher_selected = self.connections.first().map(|c| c.id);
        }
        let to_close: Vec<_> = self.sessions_for_connection(id).collect();
        if let Screen::Workspace(active_sid) = self.screen
            && to_close.contains(&active_sid)
            && let Some(survivor_sid) = self
                .sessions.values().find(|s| s.profile.id != id).map(|s| s.id)
        {
            self.sync_pane_layout(Some(active_sid), survivor_sid);
        }
        for sid in to_close {
            if let Some(worker) = &self.worker {
                worker.send(WorkerCmd::Disconnect { session_id: sid });
            }
            self.sessions.shift_remove(&sid);
            if self.rail_hovered_session == Some(sid) {
                self.rail_hovered_session = None;
            }
            if self.rail_context_menu.is_some_and(|(ctx_sid, _)| ctx_sid == sid) {
                self.rail_context_menu = None;
            }
        }
        if let Screen::Workspace(active_sid) = self.screen
            && !self.sessions.contains_key(&active_sid)
        {
            self.screen = self
                .sessions.keys().next().copied()
                .map_or(Screen::Launcher, Screen::Workspace);
        }
        self.delete_confirm_error = None;
        self.overlay = OverlayState::None;
        self.launcher_context_menu = None;
        self.workspace_states.remove(&id);
        self.workspace_load_errors.remove(&id);
        self.workspace_persist_failed.remove(&id);
        self.latest_workspace_save_req.remove(&id);
        if let Some(dir) = self.persist_enabled.then(|| self.workspace_state_dir.clone()).flatten() {
            let sent = self.worker.as_ref().is_some_and(|worker| {
                worker.try_send(WorkerCmd::DeleteWorkspaceState {
                    dir: dir.clone(),
                    connection_id: id,
                })
            });
            if !sent {
                drop(WorkspaceStateStore::at(dir).delete(id));
            }
        }
        self.set_notice(format!("Deleted connection \"{name}\""), false);
        if persist_recent {
            self.persist_merged_recent_if_needed(merged_recent);
        }
    }

    pub fn start_or_focus_connection(
        &mut self,
        connection_id: ConnectionId,
        explicit_password: Option<String>,
        database_override: Option<String>,
        tx: &mut Tx,
    ) {
        self.start_connection_inner(
            connection_id,
            explicit_password,
            database_override,
            false,
            tx,
        );
    }

    fn start_connection_inner(
        &mut self,
        connection_id: ConnectionId,
        explicit_password: Option<String>,
        database_override: Option<String>,
        force_connect: bool,
        tx: &mut Tx,
    ) {
        self.launcher_context_menu = None;
        let existing_sid = if let Some(ref db) = database_override {
            self.find_session_for_connection_and_database(connection_id, db)
        } else {
            self.find_session_for_connection(connection_id)
        };
        if !force_connect
            && explicit_password.is_none()
            && let Some(existing_sid) = existing_sid
        {
            self.overlay = OverlayState::None;
            self.switch_to_session(existing_sid, tx);
            let should_reconnect = self.worker.is_some()
                && self.sessions.get(&existing_sid).is_some_and(|sess| {
                    matches!(
                        sess.status,
                        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
                    )
                });
            if should_reconnect {
                self.reconnect_session(existing_sid, tx);
            }
            return;
        }

        let Some(profile) = self.connections.iter().find(|c| c.id == connection_id).cloned() else {
            return;
        };

        if profile.engine != DbEngine::Sqlite
            && profile.password_mode == PasswordMode::AskEveryTime
            && explicit_password.is_none()
        {
            self.overlay = OverlayState::PasswordPrompt(PasswordPromptState {
                session_id: None,
                connection_id,
                connection_name: profile.name.clone(),
                database_override,
                preferred_schema: None,
                apply_profile: false,
                password: TextEdit::new(""),
                error: None,
            });
            tx.focus_when_shown("password-prompt-input", true);
            return;
        }

        let prev_sid = match self.screen {
            Screen::Workspace(id) => Some(id),
            Screen::Launcher => None,
        };
        if let Some(prev) = prev_sid {
            self.flush_session_workspace_state(prev);
        }
        let session_id = if let Some(ref db) = database_override {
            self.find_session_for_connection_and_database(connection_id, db)
                .unwrap_or_else(|| self.alloc_session_id())
        } else {
            self.active_session()
                .filter(|s| s.profile.id == connection_id)
                .map(|s| s.id)
                .or_else(|| self.find_session_for_connection(connection_id))
                .unwrap_or_else(|| self.alloc_session_id())
        };
        if self.sessions.contains_key(&session_id) && Some(session_id) != prev_sid {
            self.flush_session_workspace_state(session_id);
        }
        let req_id = self.alloc_req_id();
        let mut session = SessionState::new(session_id, profile.clone(), req_id);
        session.target_database = database_override.clone().or_else(|| profile.database.clone());
        session.session_password = explicit_password.clone();
        self.insert_session(session);
        self.restore_session_workspace_state(session_id);
        self.sync_pane_layout(prev_sid, session_id);
        self.rail_context_menu = None;
        self.rail_hovered_session = None;
        self.screen = Screen::Workspace(session_id);
        self.overlay = OverlayState::None;
        self.sync_window_title(tx);

        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::LoadQueryLibrary {
                session_id,
                connection_id,
            });
            worker.send(WorkerCmd::Connect {
                session_id,
                req_id,
                profile,
                prompt_password: explicit_password,
                database: database_override,
                preferred_schema: None,
            });
        }
    }

    pub fn submit_password_prompt(&mut self, tx: &mut Tx) {
        let OverlayState::PasswordPrompt(ref prompt) = self.overlay else {
            return;
        };
        let pw = prompt.password.text.clone();
        let session_id = prompt.session_id;
        let connection_id = prompt.connection_id;
        let database_override = prompt.database_override.clone();
        let preferred_schema = prompt.preferred_schema.clone();
        let apply_profile = prompt.apply_profile;
        if let Some(sid) = session_id
            && self.sessions.contains_key(&sid)
        {
            if apply_profile {
                self.apply_updated_profile_to_session(sid, Some(pw), tx);
                return;
            }
            let requires_nonempty = self.sessions.get(&sid).is_some_and(|s| {
                s.profile_out_of_sync
                    && s.profile.engine != DbEngine::Sqlite
                    && s.profile.password_mode == PasswordMode::Keychain
            });
            if requires_nonempty && pw.is_empty() {
                if let OverlayState::PasswordPrompt(ref mut prompt) = self.overlay {
                    prompt.error = Some(
                        "Enter a password to reconnect to the previous target, or cancel and click Apply Profile."
                            .to_owned(),
                    );
                }
                tx.focus_when_shown("password-prompt-input", true);
                return;
            }
            let req_id = self.alloc_req_id();
            let profile = {
                let Some(session) = self.sessions.get_mut(&sid) else {
                    return;
                };
                session.session_password = Some(pw.clone());
                session.latest_req_id = req_id;
                session.active_connect_req_id = req_id;
                session.pending_db_switch_req = None;
                session.set_status(ConnectionState::Reconnecting);
                session.profile.clone()
            };
            self.overlay = OverlayState::None;
            self.screen = Screen::Workspace(sid);
            self.sync_window_title(tx);
            if let Some(worker) = &self.worker {
                worker.send(WorkerCmd::Connect {
                    session_id: sid,
                    req_id,
                    profile,
                    prompt_password: Some(pw),
                    database: database_override,
                    preferred_schema,
                });
            }
            return;
        }
        self.start_or_focus_connection(connection_id, Some(pw), database_override, tx);
    }

    pub fn open_database_session(&mut self, database: String, tx: &mut Tx) {
        let Screen::Workspace(cur_sid) = self.screen else {
            return;
        };
        let Some((conn_id, profile, out_of_sync, cur_connected, cur_active_db, cur_pw, headless_meta)) =
            self.sessions.get(&cur_sid).map(|sess| {
                let connected = sess.status.as_connected();
                let meta = connected.map(|data| {
                    (
                        data.server_version.clone(),
                        data.mysql_quote_mode,
                        data.mysql_grid_quote_mode,
                        data.postgres_session_mode.clone(),
                        data.databases.clone(),
                    )
                });
                (
                    sess.profile.id,
                    sess.profile.clone(),
                    sess.profile_out_of_sync,
                    connected.is_some(),
                    connected.and_then(|c| c.active_database.clone()),
                    sess.session_password.clone(),
                    meta,
                )
            })
        else {
            return;
        };

        if let Some(existing_sid) = self.find_session_for_connection_and_database(conn_id, &database) {
            self.overlay = OverlayState::None;
            self.switch_to_session(existing_sid, tx);
            let should_reconnect = self.worker.is_some()
                && self.sessions.get(&existing_sid).is_some_and(|sess| {
                    matches!(
                        sess.status,
                        ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
                    )
                });
            if should_reconnect {
                self.reconnect_session(existing_sid, tx);
            }
            return;
        }

        if cur_connected && cur_active_db.is_none() {
            self.select_database(database, tx);
            return;
        }

        let inherited_pw = cur_pw.or_else(|| {
            self.sessions
                .values()
                .find(|s| s.profile.id == conn_id && s.session_password.is_some())
                .and_then(|s| s.session_password.clone())
        });

        if profile.engine != DbEngine::Sqlite
            && profile.password_mode == PasswordMode::AskEveryTime
            && inherited_pw.is_none()
        {
            self.overlay = OverlayState::PasswordPrompt(PasswordPromptState {
                session_id: None,
                connection_id: conn_id,
                connection_name: profile.name.clone(),
                database_override: Some(database),
                preferred_schema: None,
                apply_profile: false,
                password: TextEdit::new(""),
                error: None,
            });
            tx.focus_when_shown("password-prompt-input", true);
            return;
        }

        let new_sid = self.alloc_session_id();
        let req_id = self.alloc_req_id();
        let mut session = SessionState::new(new_sid, profile.clone(), req_id);
        session.profile_out_of_sync = out_of_sync;
        session.target_database = Some(database.clone());
        session.session_password = inherited_pw.clone();
        if self.worker.is_none()
            && let Some((server_version, mysql_quote_mode, mysql_grid_quote_mode, postgres_session_mode, databases)) =
                headless_meta
        {
            session.status = ConnectionState::Connected(Box::new(ConnectedData {
                server_version,
                mode_seq: 0,
                mysql_quote_mode,
                mysql_grid_quote_mode,
                postgres_session_mode,
                databases,
                active_database: Some(database.clone()),
                schemas: Vec::new(),
                active_schema: None,
                objects: Vec::new(),
                expanded_columns: HashMap::new(),
                selected_object: None,
            }));
        }

        self.flush_session_workspace_state(cur_sid);
        self.insert_session(session);
        self.restore_session_workspace_state(new_sid);
        self.sync_pane_layout(Some(cur_sid), new_sid);
        self.rail_context_menu = None;
        self.rail_hovered_session = None;
        self.overlay = OverlayState::None;
        self.screen = Screen::Workspace(new_sid);
        self.sync_window_title(tx);

        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::LoadQueryLibrary {
                session_id: new_sid,
                connection_id: conn_id,
            });
            worker.send(WorkerCmd::Connect {
                session_id: new_sid,
                req_id,
                profile,
                prompt_password: inherited_pw,
                database: Some(database),
                preferred_schema: None,
            });
        }
    }

    pub fn select_database(&mut self, database: String, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        if let Some(dirty_tab_id) = self
            .sessions
            .get(&session_id)
            .and_then(SessionState::first_dirty_table_tab_id)
        {
            self.overlay = OverlayState::None;
            self.focus_dirty_table_tab(session_id, dirty_tab_id, tx);
            self.set_notice("Commit or discard staged changes before switching database", true);
            return;
        }
        let has_worker = self.worker.is_some();
        let immediate_switch = !has_worker
            || !self
                .sessions
                .get(&session_id)
                .is_some_and(|s| matches!(s.status, ConnectionState::Connected(_)));
        if immediate_switch
            && self
                .sessions
                .get(&session_id)
                .and_then(|s| s.workspace_scope.as_deref())
                .is_some_and(|old| old != database.as_str())
        {
            self.flush_session_workspace_state(session_id);
        }
        let req_id = self.alloc_req_id();
        let (profile, prompt_password) = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            session.latest_req_id = req_id;
            let profile = session.profile.clone();
            let prompt_password = session.session_password.clone();

            if !immediate_switch {
                session.pending_db_switch_req = Some(req_id);
            } else {
                session.active_connect_req_id = req_id;
                session.pending_db_switch_req = has_worker.then_some(req_id);
                session.target_database = Some(database.clone());
                if let ConnectionState::Connected(ref mut data) = session.status {
                    data.active_database = Some(database.clone());
                    data.selected_object = None;
                    data.expanded_columns.clear();
                } else {
                    session.set_status(ConnectionState::Connecting);
                    session.reconnect_context = ReconnectContext {
                        active_database: Some(database.clone()),
                        active_schema: None,
                        selected_object: None,
                    };
                }
                session.tabs.retain(|t| matches!(t.content, TabContent::Query(_)));
                if let Some(active) = session.active_tab
                    && !session.tabs.iter().any(|t| t.id == active)
                {
                    session.active_tab = session.tabs.last().map(|t| t.id);
                }
                session.tab_drag = TabDragState::new();
            }
            (profile, prompt_password)
        };
        if immediate_switch {
            self.restore_session_workspace_state(session_id);
            self.sync_window_title(tx);
        }

        self.overlay = OverlayState::None;

        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::SelectDatabase {
                session_id,
                req_id,
                profile,
                prompt_password,
                database,
            });
        }
    }

    pub fn select_schema(&mut self, schema: String) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let req_id = self.alloc_req_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let connect_req_id = session.active_connect_req_id;
        session.latest_req_id = req_id;
        session.schema_dropdown_open = false;
        if let ConnectionState::Connected(ref mut data) = session.status {
            data.active_schema = Some(schema.clone());
            data.selected_object = None;
            data.expanded_columns.clear();
        }
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::SelectSchema {
                session_id,
                req_id,
                connect_req_id,
                schema,
            });
        }
    }

    pub fn toggle_object_expand(&mut self, schema: String, object: String) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let key = (schema.clone(), object.clone());
        let req_id = self.alloc_req_id();
        let (connect_req_id, need_load) = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let connect_req_id = session.active_connect_req_id;
            let Some(connected) = session.status.as_connected_mut() else {
                return;
            };
            let need = match connected.expanded_columns.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    entry.remove();
                    false
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ColumnLoadState::Loading(req_id));
                    true
                }
            };
            (connect_req_id, need)
        };
        if need_load && let Some(worker) = &self.worker {
            worker.send(WorkerCmd::LoadColumns {
                session_id,
                req_id,
                connect_req_id,
                schema,
                object,
            });
        }
    }

    pub fn select_object(&mut self, schema: String, object: String, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let key = (schema.clone(), object.clone());
        let has_worker = self.worker.is_some();

        let existing_tab_id = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let Some(connected) = session.status.as_connected_mut() else {
                return;
            };
            connected.selected_object = Some(key);
            session
                .tabs
                .iter()
                .find(|t| t.schema_and_name() == Some((schema.as_str(), object.as_str())))
                .map(|t| t.id)
        };

        if let Some(tab_id) = existing_tab_id {
            if let Some(session) = self.sessions.get_mut(&session_id) {
                session.active_tab = Some(tab_id);
            }
            self.sync_window_title(tx);
            return;
        }

        let tab_id = self.alloc_tab_id();
        let page_req = has_worker.then(|| self.alloc_req_id());
        let struct_req = has_worker.then(|| self.alloc_req_id());

        let (connect_req_id, page_request) = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let connect_req_id = session.active_connect_req_id;
            let kind = session
                .status
                .as_connected()
                .and_then(|c| {
                    c.objects
                        .iter()
                        .find(|o| o.schema == schema && o.name == object)
                        .map(|o| o.kind)
                })
                .unwrap_or(DbObjectKind::Table);
            let tab = WorkspaceTab::new_table(
                tab_id,
                session.profile.engine,
                schema.clone(),
                object.clone(),
                kind,
                page_req,
                struct_req,
            );
            let req = tab.as_table().map(TableTabState::page_request);
            session.tabs.push(tab);
            session.active_tab = Some(tab_id);
            (connect_req_id, req)
        };

        self.sync_window_title(tx);
        if let Some(worker) = &self.worker {
            if let (Some(req_id), Some(request)) = (page_req, page_request) {
                worker.send(WorkerCmd::FetchTablePage {
                    session_id,
                    tab_id,
                    req_id,
                    connect_req_id,
                    request,
                });
            }
            if let Some(req_id) = struct_req {
                worker.send(WorkerCmd::DescribeTable {
                    session_id,
                    tab_id,
                    req_id,
                    connect_req_id,
                    schema,
                    table: object,
                });
            }
        }
    }

    pub fn activate_tab(&mut self, tab_id: TabId, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let Some(tab) = session.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let target = tab.schema_and_name().map(|(s, n)| (s.to_owned(), n.to_owned()));
        session.active_tab = Some(tab_id);
        if let Some(obj) = target
            && let ConnectionState::Connected(ref mut data) = session.status
        {
            data.selected_object = Some(obj);
        }
        self.flush_session_workspace_state(session_id);
        self.sync_window_title(tx);
    }

    fn can_close(&mut self, request: &CloseRequest, tx: &mut Tx) -> bool {
        if matches!(request.target, CloseTarget::App | CloseTarget::Restart)
            && (self.pending_profile_save.is_some() || self.pending_profile_delete.is_some())
        {
            let message = if self.pending_profile_save.is_some() {
                "Wait for the connection save to finish before closing."
            } else {
                "Wait for the connection deletion to finish before closing."
            };
            self.set_notice(message, true);
            return false;
        }

        loop {
            let blocker = self.sessions.iter().find_map(|(&sid, session)| {
                session.tabs.iter().find_map(|tab| {
                    if !request.includes(sid, tab.id) {
                        return None;
                    }
                    tab.close_blocker().map(|reason| (sid, tab.id, reason))
                })
            });
            let Some((sid, tid, reason)) = blocker else { break };
            let message = match reason {
                CloseBlocker::Running(message) => message.to_owned(),
                CloseBlocker::Staged => "Review staged edits before closing.".to_owned(),
                CloseBlocker::InlineEdit(result) => {
                    let Some(session) = self.sessions.get_mut(&sid) else { return false };
                    match session.stage_for_close(tid, result) {
                        Ok(()) => continue,
                        Err(message) => message,
                    }
                }
            };
            if !matches!(self.overlay, OverlayState::None | OverlayState::Settings | OverlayState::About) {
                self.set_notice("Finish or cancel the open dialog before closing.", true);
                return false;
            }
            self.overlay = OverlayState::None;
            self.switch_to_session(sid, tx);
            self.activate_tab(tid, tx);
            match reason {
                CloseBlocker::Staged => self.focus_dirty_table_tab(sid, tid, tx),
                CloseBlocker::InlineEdit(result) => {
                    if let Some(tab) = self.active_session_mut().and_then(SessionState::active_tab_mut) {
                        tab.recover_inline_editor(result, tx);
                    }
                }
                CloseBlocker::Running(_) => {}
            }
            self.set_notice(message, true);
            return false;
        }

        let CloseTarget::Tab(sid, tid) = request.target else {
            return true;
        };
        let is_dirty_query = self
            .sessions
            .get(&sid)
            .and_then(|session| session.tabs.iter().find(|t| t.id == tid))
            .and_then(WorkspaceTab::as_query)
            .is_some_and(|q| q.is_dirty() && request.discarded.get(&tid) != Some(&q.editor.text));
        if !is_dirty_query {
            return true;
        }
        if !matches!(self.overlay, OverlayState::None | OverlayState::Settings | OverlayState::About) {
            self.set_notice("Finish or cancel the open dialog before closing.", true);
            return false;
        }
        self.switch_to_session(sid, tx);
        self.activate_tab(tid, tx);
        self.show_save_query(Some(request.clone()), tx);
        false
    }

    fn resume_close(&mut self, request: CloseRequest, tx: &mut Tx) {
        if !self.can_close(&request, tx) {
            return;
        }
        match request.target {
            CloseTarget::Tab(sid, tid) => self.remove_tab(sid, tid, tx),
            CloseTarget::Session(sid) => self.remove_session(sid, tx),
            CloseTarget::App => {
                self.flush_all_workspace_states();
                tx.quit();
            }
            CloseTarget::Restart => {
                self.flush_all_workspace_states();
                if let Some(bridge) = &self.update_bridge {
                    bridge.restart_to_update();
                }
            }
        }
    }

    pub fn close_tab(&mut self, tab_id: TabId, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else { return };
        self.resume_close(CloseRequest::new(CloseTarget::Tab(session_id, tab_id)), tx);
    }

    fn remove_tab(&mut self, session_id: SessionId, tab_id: TabId, tx: &mut Tx) {
        let Some(session) = self.sessions.get_mut(&session_id) else { return };
        let Some(pos) = session.tabs.iter().position(|t| t.id == tab_id) else { return };
        session.tabs.remove(pos);
        if session.active_tab == Some(tab_id) {
            let next_id = if pos < session.tabs.len() {
                Some(session.tabs[pos].id)
            } else {
                session.tabs.last().map(|t| t.id)
            };
            session.active_tab = next_id;
        }
        let next_obj = session
            .active_tab()
            .and_then(|t| t.schema_and_name().map(|(s, n)| (s.to_owned(), n.to_owned())));
        if let ConnectionState::Connected(ref mut data) = session.status {
            data.selected_object = next_obj;
        }
        self.flush_session_workspace_state(session_id);
        self.sync_window_title(tx);
    }

    pub fn close_active_tab(&mut self, tx: &mut Tx) -> bool {
        let Some(tab_id) = self.active_session().and_then(|s| s.active_tab) else {
            return false;
        };
        self.close_tab(tab_id, tx);
        true
    }

    pub fn cycle_tab(&mut self, delta: isize, tx: &mut Tx) -> bool {
        let Some(session) = self.active_session() else {
            return false;
        };
        let len = session.tabs.len();
        if len < 2 {
            return false;
        }
        let cur = session
            .active_tab
            .and_then(|id| session.tabs.iter().position(|t| t.id == id))
            .unwrap_or(0);
        let next_idx = (cur as isize + delta).rem_euclid(len as isize) as usize;
        let next_id = session.tabs[next_idx].id;
        self.activate_tab(next_id, tx);
        true
    }

    pub fn reorder_tabs(&mut self, from: usize, to: usize) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        if from >= session.tabs.len() {
            return;
        }
        let tab = session.tabs.remove(from);
        let dest = to.min(session.tabs.len());
        session.tabs.insert(dest, tab);
        self.flush_session_workspace_state(session_id);
    }

    pub fn set_active_tab_view_mode(&mut self, mode: TableViewMode) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let has_worker = self.worker.is_some();
        let req_id = has_worker.then(|| self.alloc_req_id());
        let desc_target = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let connect_req_id = session.active_connect_req_id;
            let Some(tab_id) = session.active_tab else {
                return;
            };
            let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) else {
                return;
            };
            tab.view_mode = mode;
            tab.header_menu = None;
            tab.page_size_open = false;
            if has_worker
                && matches!(mode, TableViewMode::Structure | TableViewMode::Indexes)
                && tab.structure.is_none()
                && !tab.structure_loading
                && let Some(rid) = req_id
            {
                tab.structure_loading = true;
                tab.latest_structure_req = Some(rid);
                Some((tab_id, rid, connect_req_id, tab.schema.clone(), tab.object_name.clone()))
            } else {
                None
            }
        };
        if let (Some(worker), Some((tab_id, rid, connect_req_id, schema, table))) =
            (&self.worker, desc_target)
        {
            worker.send(WorkerCmd::DescribeTable {
                session_id,
                tab_id,
                req_id: rid,
                connect_req_id,
                schema,
                table,
            });
        }
    }

    fn dispatch_table_tab_page(&mut self, tab_id: TabId, request: Option<PageRequest>) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let has_worker = self.worker.is_some();
        let req_id = has_worker.then(|| self.alloc_req_id());
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let connect_req_id = session.active_connect_req_id;
        let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) else {
            return;
        };
        tab.header_menu = None;
        tab.row_menu = None;
        tab.space_menu = None;
        tab.page_size_open = false;
        let request = request.unwrap_or_else(|| tab.page_request());
        tab.start_page(req_id, &request);
        if let (Some(worker), Some(rid)) = (&self.worker, req_id) {
            worker.send(WorkerCmd::FetchTablePage {
                session_id,
                tab_id,
                req_id: rid,
                connect_req_id,
                request,
            });
        }
    }

    pub fn apply_active_tab_filter(&mut self) {
        self.submit_active_filter(false);
    }

    pub fn clear_active_tab_filter(&mut self) {
        if let Some(tab) = self.active_session_mut().and_then(SessionState::active_table_tab_mut)
            && tab.applied_filter.is_none() && !tab.filter_pending()
        {
            tab.filter_input.clear();
            tab.filter_error = None;
            return;
        }
        self.submit_active_filter(true);
    }

    fn submit_active_filter(&mut self, clear: bool) {
        let Some(session) = self.active_session() else { return };
        let engine = session.profile.engine;
        let sql_mode = session.grid_sql_mode();
        let action = if clear { "clearing filter" } else { "filtering rows" };
        let Some(tab) = self.prepare_page_change(action) else { return };
        if clear {
            tab.filter_input = TextEdit::new("");
        }
        let filter = tab.filter_input.text.trim();
        if !(engine == DbEngine::Mysql && sql_mode.mysql.is_none())
            && let Err(err) = validate_table_filter_where(engine, filter, sql_mode)
        {
            // A late reply to an earlier filter must not replace this failure or a restored filter.
            if tab.filter_pending() {
                tab.latest_page_req = None;
                tab.requested_page = None;
                tab.page_loading = false;
                tab.auto_select_first_row = false;
            }
            tab.filter_error = Some(FilterError::Details(err));
            return;
        }
        let request = PageRequest {
            filter_where: (!filter.is_empty()).then(|| filter.to_owned()),
            offset: 0,
            ..tab.page_request()
        };
        tab.filter_error = None;
        tab.clear_selection();
        let tab_id = tab.tab_id;
        self.dispatch_table_tab_page(tab_id, Some(request));
    }

    pub fn sort_active_tab(&mut self, column: String, ascending: bool) {
        self.change_active_page("sorting rows", |_, request| {
            request.sort = Some(SortSpec { column, ascending });
        });
    }

    pub fn clear_active_tab_sort(&mut self) {
        self.change_active_page("clearing sort", |_, request| request.sort = None);
    }

    pub fn set_active_tab_page_size(&mut self, page_size: i64) {
        self.change_active_page("changing page size", |_, request| request.limit = page_size.clamp(10, 5000));
    }

    pub fn paginate_active_tab(&mut self, next: bool) {
        let Some(tab) = self.active_session().and_then(SessionState::active_table_tab) else { return };
        if tab.page_loading || (next && !tab.page.as_ref().is_some_and(|p| p.has_more)) || (!next && tab.offset == 0) {
            return;
        }
        self.change_active_page("changing page", |tab, request| {
            request.offset = if next { tab.offset + tab.page_size } else { (tab.offset - tab.page_size).max(0) };
        });
    }

    fn prepare_page_change(&mut self, action: &str) -> Option<&mut TableTabState> {
        let tab = self.active_session_mut()?.active_table_tab_mut()?;
        // Rune toggles the header before on_sort. Keep it aligned with the displayed rows.
        tab.sync_sort_header();
        tab.page_size_open = false;
        if tab.staged.has_changes() || tab.committing {
            tab.diff_drawer_open = true;
            self.set_notice(format!("Commit or discard staged changes before {action}"), true);
            return None;
        }
        self.active_session_mut()?.active_table_tab_mut()
    }

    fn change_active_page(&mut self, action: &str, change: impl FnOnce(&TableTabState, &mut PageRequest)) {
        let Some(tab) = self.prepare_page_change(action) else { return };
        if tab.filter_pending() {
            self.set_notice(format!("Wait for the filter to finish before {action}"), false);
            return;
        }
        let mut request = tab.page_request();
        request.offset = 0;
        change(tab, &mut request);
        tab.clear_selection();
        let tab_id = tab.tab_id;
        self.dispatch_table_tab_page(tab_id, Some(request));
    }

    pub fn clear_active_session_menus(&mut self) {
        let Some(session) = self.active_session_mut() else {
            return;
        };
        session.sidebar_obj_menu = None;
        session.workspace_menu = None;
        for wtab in &mut session.tabs {
            match &mut wtab.content {
                TabContent::Table(t) => {
                    t.row_menu = None;
                    t.header_menu = None;
                    t.space_menu = None;
                }
                TabContent::Query(q) => {
                    q.actions_menu.close();
                    q.limit_dropdown_open = false;
                    for res in &mut q.results {
                        res.row_menu = None;
                        res.space_menu = None;
                    }
                }
            }
        }
    }

    pub fn reload_table_tab(&mut self, tab_id: TabId) {
        self.clear_active_session_menus();
        let Some(session) = self.active_session_mut() else { return };
        let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) else { return };
        if tab.staged.has_changes() || tab.committing {
            tab.diff_drawer_open = true;
            session.active_tab = Some(tab_id);
            self.set_notice("Commit or discard staged changes before reloading table", true);
            return;
        }
        if tab.filter_pending() {
            self.set_notice("Wait for the filter to finish before reloading", false);
            return;
        }
        self.dispatch_table_tab_page(tab_id, None);
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        if self.worker.is_none() {
            return;
        }
        let req_id = self.alloc_req_id();
        let col_req_id = self.alloc_req_id();
        let Some((connect_req_id, schema, table, reload_sidebar_cols)) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|session| {
                let connect_req_id = session.active_connect_req_id;
                let (schema, table) = {
                    let tab = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut)?;
                    tab.structure_loading = true;
                    tab.latest_structure_req = Some(req_id);
                    (tab.schema.clone(), tab.object_name.clone())
                };
                let reload_sidebar_cols = session.status.as_connected_mut().is_some_and(|connected| {
                    if let std::collections::hash_map::Entry::Occupied(mut entry) =
                        connected.expanded_columns.entry((schema.clone(), table.clone()))
                    {
                        entry.insert(ColumnLoadState::Loading(col_req_id));
                        true
                    } else {
                        false
                    }
                });
                Some((connect_req_id, schema, table, reload_sidebar_cols))
            })
        else {
            return;
        };
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::DescribeTable {
                session_id,
                tab_id,
                req_id,
                connect_req_id,
                schema: schema.clone(),
                table: table.clone(),
            });
            if reload_sidebar_cols {
                worker.send(WorkerCmd::LoadColumns {
                    session_id,
                    req_id: col_req_id,
                    connect_req_id,
                    schema,
                    object: table,
                });
            }
        }
    }

    pub fn reload_open_table_in_sidebar(&mut self, schema: &str, object_name: &str) {
        let tab_id = self.active_session().and_then(|session| {
            session
                .tabs
                .iter()
                .find(|t| matches!(&t.content, TabContent::Table(tt) if tt.schema == schema && tt.object_name == object_name))
                .map(|t| t.id)
        });
        if let Some(tab_id) = tab_id {
            self.reload_table_tab(tab_id);
        }
    }

    fn upsert_saved_query_entry(list: &mut Vec<SavedQuery>, saved: &SavedQuery) {
        list.retain(|q| q.id != saved.id);
        list.push(saved.clone());
        list.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    }

    fn reconcile_tab_with_saved_query(tab: &mut QueryTabState, saved: Option<&SavedQuery>) -> bool {
        let mut changed = false;
        if let Some(sq) = saved {
            if tab.title != sq.name {
                tab.title = sq.name.clone();
                changed = true;
            }
            if tab.editor.text == tab.saved_snapshot {
                if tab.saved_snapshot != sq.sql {
                    tab.editor = TextEdit::new(&sq.sql).with_line_home_end(true);
                    tab.saved_snapshot = sq.sql.clone();
                    changed = true;
                }
            } else if tab.saved_snapshot != sq.sql {
                tab.saved_snapshot = sq.sql.clone();
                changed = true;
            }
        } else {
            tab.saved_query_id = None;
            tab.saved_snapshot.clear();
            changed = true;
        }
        changed
    }

    fn dispatch_query_result_refresh(
        &mut self,
        session_id: SessionId,
        tab_id: TabId,
        result_idx: usize,
        sql: String,
        row_limit: Option<usize>,
        expected_sql_mode: SqlSessionMode,
    ) {
        let Some(connect_req_id) = self.sessions.get(&session_id).map(|s| s.active_connect_req_id) else {
            return;
        };
        let req_id = self.alloc_req_id();
        if let Some(res) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.tab_mut(tab_id))
            .and_then(WorkspaceTab::as_query_mut)
            .and_then(|q| q.results.get_mut(result_idx))
        {
            res.refreshing = true;
            res.pending_statement = None;
            res.refresh_req_id = Some(req_id);
        }
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::RefreshQueryResult {
                session_id,
                tab_id,
                result_idx,
                req_id,
                connect_req_id,
                sql,
                row_limit,
                expected_sql_mode,
            });
        }
    }

    pub fn refresh_active_query_result(&mut self) {
        self.clear_active_session_menus();
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        struct ReadyRefresh {
            tab_id: TabId,
            result_idx: usize,
            result_gen: u64,
            engine: DbEngine,
            policy: SafetyPolicy,
            env: EnvTag,
            sql: String,
            row_limit: Option<usize>,
            sql_mode: SqlSessionMode,
        }
        let ready = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let engine = session.profile.engine;
            let policy = session.profile.safety;
            let env = session.profile.env;
            let sql_mode = session.sql_mode();
            let is_connected = session.status.as_connected().is_some();
            let Some(tab_id) = session.active_tab else {
                return;
            };
            let Some(q) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut) else {
                return;
            };
            if q.running {
                return;
            }
            let result_idx = q.active_result;
            let result_gen = q.result_gen;
            let Some(res) = q.active_result_if_visible_mut() else {
                return;
            };
            if !res.statement.is_tabular() {
                return;
            }
            res.row_menu = None;
            res.space_menu = None;
            if res.staged.has_changes() || res.committing {
                res.rebuild_diff_state(engine);
                res.diff_drawer_open = true;
                self.set_notice("Commit or discard staged changes before refreshing query result", true);
                return;
            }
            if !is_connected {
                self.set_notice("Database is not connected. Reconnect before refreshing.", true);
                return;
            }
            if res.refreshing {
                return;
            }
            let sql = res.statement.sql.trim().to_owned();
            if sql.is_empty() {
                return;
            }
            ReadyRefresh {
                tab_id,
                result_idx,
                result_gen,
                engine,
                policy,
                env,
                sql,
                row_limit: q.row_limit,
                sql_mode,
            }
        };
        match evaluate_sql_safety_for_engine_with_session_mode(
            ready.engine,
            ready.policy,
            ready.env,
            std::slice::from_ref(&ready.sql),
            ready.sql_mode.clone(),
        ) {
            SafetyDecision::Allow => {
                self.dispatch_query_result_refresh(
                    session_id,
                    ready.tab_id,
                    ready.result_idx,
                    ready.sql,
                    ready.row_limit,
                    ready.sql_mode,
                );
            }
            SafetyDecision::Block { reason, .. } => {
                self.set_notice(reason, true);
            }
            decision @ SafetyDecision::RequireConfirmation { .. } => {
                self.show_safety_confirmation(
                    session_id,
                    ready.tab_id,
                    decision,
                    PendingProtectedAction::RefreshQueryResult {
                        result_idx: ready.result_idx,
                        result_gen: ready.result_gen,
                        sql: ready.sql,
                        row_limit: ready.row_limit,
                        approved_sql_mode: ready.sql_mode,
                    },
                );
            }
        }
    }

    pub fn reload_active_tab(&mut self) {
        let Some((tab_id, is_table)) = self
            .active_session()
            .and_then(SessionState::active_tab)
            .map(|t| (t.id, matches!(t.content, TabContent::Table(_))))
        else {
            return;
        };
        if is_table {
            self.reload_table_tab(tab_id);
        } else {
            self.refresh_active_query_result();
        }
    }

    pub fn select_active_tab_row(&mut self, row_id: &str) {
        let target_key = if let Some(idx) = row_id.strip_prefix("r-").and_then(|s| s.parse::<usize>().ok()) {
            Some(RowKey::Existing(idx))
        } else {
            row_id
                .strip_prefix("new-")
                .and_then(|s| s.parse::<u64>().ok())
                .map(|draft_num| RowKey::Draft(DraftRowId(draft_num)))
        };
        let Some(target_key) = target_key else {
            return;
        };
        let editing_other_row = self
            .active_session()
            .and_then(SessionState::active_tab)
            .is_some_and(|tab| match &tab.content {
                TabContent::Table(t) => t.editing_cell.as_ref().is_some_and(|e| e.row_key != target_key),
                TabContent::Query(q) => q
                    .active_result_state()
                    .and_then(|r| r.editing_cell.as_ref())
                    .is_some_and(|e| e.row_key != target_key),
            });
        if editing_other_row && !self.commit_inline_cell_edit() {
            if let Some(tab) = self.active_session_mut().and_then(SessionState::active_tab_mut) {
                match &mut tab.content {
                    TabContent::Table(t) => {
                        if let Some(prev) = t.selection.row().or_else(|| t.editing_cell.as_ref().map(|e| e.row_key)) {
                            t.data_table.select(prev.id_string());
                        } else {
                            t.data_table.clear_selection();
                        }
                    }
                    TabContent::Query(q) => {
                        if let Some(res) = q.active_result_state_mut() {
                            if let Some(prev) = res.selection.row().or_else(|| res.editing_cell.as_ref().map(|e| e.row_key)) {
                                res.table.select(prev.id_string());
                            } else {
                                res.table.clear_selection();
                            }
                        }
                    }
                }
            }
            return;
        }
        let Some(tab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return;
        };
        match &mut tab.content {
            TabContent::Table(t) => {
                t.selection.select_row(target_key);
                t.row_menu = None;
                if t.editing_cell.as_ref().is_some_and(|e| e.row_key != target_key) {
                    t.editing_cell = None;
                }
            }
            TabContent::Query(q) => {
                if let Some(res) = q.active_result_state_mut() {
                    res.selection.select_row(target_key);
                    res.row_menu = None;
                    if res.editing_cell.as_ref().is_some_and(|e| e.row_key != target_key) {
                        res.editing_cell = None;
                    }
                }
            }
        }
    }

    pub fn clear_active_tab_row_selection(&mut self) {
        if !self.commit_inline_cell_edit() {
            return;
        }
        let Some(tab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return;
        };
        match &mut tab.content {
            TabContent::Table(t) => {
                t.clear_selection();
            }
            TabContent::Query(q) => {
                if let Some(res) = q.active_result_state_mut() {
                    res.clear_selection();
                }
            }
        }
    }

    pub fn open_new_query_tab(&mut self, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let tab_id = self.alloc_tab_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let seq = session.query_seq;
        session.query_seq += 1;
        let tab = WorkspaceTab::new_query(tab_id, format!("Query {seq}"), String::new(), None);
        session.tabs.push(tab);
        session.active_tab = Some(tab_id);
        let editor_key = format!("sql-editor-{}", tab_id.get());
        self.flush_session_workspace_state(session_id);
        self.sync_window_title(tx);
        tx.focus_when_shown_in(editor_key, "input", true);
    }

    pub fn insert_newline_in_active_query_editor(&mut self) {
        if self.active_session().and_then(SessionState::active_query_tab).is_some() {
            self.active_query_editor_mut().insert("\n");
            self.schedule_active_session_workspace_autosave_pending();
        }
    }

    pub fn format_active_query_sql(&mut self) -> bool {
        let Screen::Workspace(session_id) = self.screen else {
            return false;
        };
        let Some(tab) = self.sessions.get_mut(&session_id).and_then(SessionState::active_query_tab_mut) else {
            return false;
        };
        let formatted = format_sql(&tab.editor.text);
        if formatted == tab.editor.text {
            return true;
        }
        let len = tab.editor.text.len();
        tab.editor.set_selection(0, len);
        tab.editor.insert(&formatted);
        self.flush_session_workspace_state(session_id);
        true
    }

    pub fn set_active_query_row_limit(&mut self, limit: Option<usize>) {
        if let Some(tab) = self.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            tab.row_limit = limit;
            tab.limit_dropdown_open = false;
        }
    }

    pub fn select_active_query_result_tab(&mut self, index: usize) {
        let should_commit = self
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|tab| {
                index < tab.results.len()
                    && index != tab.active_result
                    && tab
                        .active_result_if_visible()
                        .is_some_and(|res| res.editing_cell.is_some())
            });
        if should_commit && !self.commit_inline_cell_edit() {
            return;
        }
        if let Some(tab) = self.active_session_mut().and_then(SessionState::active_query_tab_mut)
            && index < tab.results.len()
        {
            if let Some(prev) = tab.active_result_state_mut() {
                prev.row_menu = None;
                prev.fk_peek = None;
            }
            tab.active_result = index;
            tab.show_explain = false;
        }
    }

    pub fn show_active_query_explain_tab(&mut self) {
        let should_commit = self
            .active_session()
            .and_then(SessionState::active_query_tab)
            .is_some_and(|tab| {
                tab.active_result_if_visible()
                    .is_some_and(|res| res.editing_cell.is_some())
            });
        if should_commit && !self.commit_inline_cell_edit() {
            return;
        }
        if let Some(tab) = self.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            if let Some(prev) = tab.active_result_state_mut() {
                prev.row_menu = None;
                prev.fk_peek = None;
            }
            tab.show_explain = true;
        }
    }

    pub fn set_active_query_split_ratio(&mut self, ratio: f32) {
        if let Some(tab) = self.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            tab.split_ratio = ratio.clamp(0.18, 0.80);
        }
    }

    pub fn toggle_active_inspector_json_pretty(&mut self) {
        let Some(tab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return;
        };
        match &mut tab.content {
            TabContent::Table(t) => t.inspector_json_pretty = !t.inspector_json_pretty,
            TabContent::Query(q) => q.inspector_json_pretty = !q.inspector_json_pretty,
        }
    }

    pub fn handle_primary_save(&mut self, tx: &mut Tx) -> bool {
        if !self.commit_inline_cell_edit() {
            return true;
        }
        let is_table = self
            .active_session()
            .and_then(SessionState::active_table_tab)
            .is_some();
        if is_table {
            if let Some(tab) = self.active_session().and_then(SessionState::active_table_tab)
                && tab.staged.has_changes()
            {
                self.open_staged_diff_drawer();
            } else {
                self.set_notice("No staged changes to review", false);
            }
            return true;
        }
        self.open_save_query_modal(tx)
    }

    pub fn select_table_cell(&mut self, row_key: RowKey, col_idx: usize) -> bool {
        let editing_other_cell = self
            .active_session()
            .and_then(SessionState::active_tab)
            .is_some_and(|wtab| match &wtab.content {
                TabContent::Table(tab) => tab
                    .editing_cell
                    .as_ref()
                    .is_some_and(|e| e.row_key != row_key || e.col_idx != col_idx),
                TabContent::Query(q) => q
                    .active_result_if_visible()
                    .and_then(|res| res.editing_cell.as_ref())
                    .is_some_and(|e| e.row_key != row_key || e.col_idx != col_idx),
            });
        if editing_other_cell && !self.commit_inline_cell_edit() {
            return false;
        }
        let Some(wtab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return false;
        };
        match &mut wtab.content {
            TabContent::Table(tab) => {
                let row_id = row_key.id_string();
                tab.selection = GridSelection::Cell(row_key, col_idx);
                tab.row_menu = None;
                tab.data_table.select(row_id);
                if tab
                    .editing_cell
                    .as_ref()
                    .is_some_and(|e| e.row_key != row_key || e.col_idx != col_idx)
                {
                    tab.editing_cell = None;
                }
            }
            TabContent::Query(q) => {
                let Some(res) = q.active_result_if_visible_mut() else {
                    return false;
                };
                let row_id = row_key.id_string();
                res.selection = GridSelection::Cell(row_key, col_idx);
                res.row_menu = None;
                res.table.select(row_id);
                if res
                    .editing_cell
                    .as_ref()
                    .is_some_and(|e| e.row_key != row_key || e.col_idx != col_idx)
                {
                    res.editing_cell = None;
                }
            }
        }
        true
    }

    pub fn begin_cell_edit(&mut self, row_key: RowKey, col_idx: usize, tx: &mut Tx) -> bool {
        let Screen::Workspace(sid) = self.screen else {
            return false;
        };
        let Some(session) = self.sessions.get(&sid) else {
            return false;
        };
        let active_edit = match session.editable_grid(row_key, col_idx) {
            Ok(Some(grid)) => {
                let Some(editor) = grid.cell_editor(row_key, col_idx) else { return false };
                editor
            }
            Ok(None) => return false,
            Err(reason) => {
                self.set_notice(reason, true);
                return false;
            }
        };
        if !self.select_table_cell(row_key, col_idx) {
            return false;
        }
        let Some(wtab_mut) = self.sessions.get_mut(&sid).and_then(SessionState::active_tab_mut) else {
            return false;
        };
        let table_key = match &mut wtab_mut.content {
            TabContent::Table(tab_mut) => {
                tab_mut.editing_cell = Some(active_edit);
                tab_mut.fk_peek = None;
                tab_mut.row_menu = None;
                format!("tb-data-{}", tab_mut.tab_id.get())
            }
            TabContent::Query(q_mut) => {
                let Some(res_mut) = q_mut.active_result_if_visible_mut() else {
                    return false;
                };
                res_mut.editing_cell = Some(active_edit);
                res_mut.fk_peek = None;
                res_mut.row_menu = None;
                res_mut.table_key.clone()
            }
        };
        row_key.focus_editor(table_key, tx);
        true
    }

    pub fn cancel_inline_cell_edit(&mut self) {
        if let Some(editor) = self
            .active_session_mut()
            .and_then(SessionState::active_tab_mut)
            .and_then(WorkspaceTab::editing_cell_mut)
        {
            *editor = None;
        }
    }

    pub fn commit_inline_cell_edit(&mut self) -> bool {
        if let Some(session) = self.active_session_mut()
            && let Err(reason) = session.stage_inline_edit()
        {
            self.set_notice(reason, true);
            return false;
        }
        true
    }

    pub fn commit_and_advance_inline_cell_edit(&mut self, backward: bool, tx: &mut Tx) -> bool {
        let next_target: Option<(RowKey, usize)> = {
            let Some(session) = self.active_session() else {
                return false;
            };
            let engine = session.profile.engine;
            let policy = session.profile.safety;
            let Some(wtab) = session.active_tab() else {
                return false;
            };
            match &wtab.content {
                TabContent::Table(tab) => {
                    let Some(editing) = tab.editing_cell.as_ref() else {
                        return false;
                    };
                    let Some(cols) = tab.columns() else {
                        return false;
                    };
                    editing.next_column(cols.len(), backward, |&ci| !tab.data_table.is_column_hidden(&cols[ci].name))
                }
                TabContent::Query(q) => {
                    let Some(res) = q.active_result_if_visible() else {
                        return false;
                    };
                    let Some(editing) = res.editing_cell.as_ref() else {
                        return false;
                    };
                    editing.next_column(res.statement.columns.len(), backward, |&ci| {
                        !res.table.is_column_hidden(&format!("c-{ci}"))
                            && res.can_edit_cell(engine, policy, editing.row_key, ci).is_ok()
                    })
                }
            }
        };
        if !self.commit_inline_cell_edit() {
            return true;
        }
        if let Some((row_key, next_col)) = next_target {
            self.begin_cell_edit(row_key, next_col, tx);
        }
        true
    }

    pub fn stage_cell_null(&mut self, row: RowKey, col: usize) {
        self.apply_grid_edit(row, GridEdit::Set(col, StagedCellValue::Null));
    }

    fn apply_grid_edit(&mut self, row: RowKey, edit: GridEdit) {
        if let Some(session) = self.active_session_mut()
            && let Err(reason) = session.apply_grid_edit(row, edit)
        {
            self.set_notice(reason, true);
        }
    }

    pub fn insert_staged_row(&mut self, tx: &mut Tx) -> bool {
        let outcome: Result<(RowKey, usize), String> = {
            let Some(session) = self.active_session_mut() else {
                return false;
            };
            let engine = session.profile.engine;
            let policy = session.profile.safety;
            if let Err(reason) = session.check_grid_ready() {
                self.set_notice(reason, true);
                return false;
            }
            let Some(wtab) = session.active_tab_mut() else {
                return false;
            };
            match &mut wtab.content {
                TabContent::Table(tab) => {
                    if let Err(reason) = tab.can_edit_table(policy) {
                        Err(reason)
                    } else if let Some(cols) = tab.columns().map(|c| c.to_vec()) {
                        let draft_id = tab.staged.stage_insert_row(&cols);
                        let col_idx = cols
                            .iter()
                            .position(|c| c.default_expr.is_none() && !c.is_primary_key)
                            .unwrap_or(0);
                        tab.mark_staged_mutated();
                        tab.commit_error = None;
                        tab.fk_peek = None;
                        tab.row_menu = None;
                        tab.rebuild_diff_state();
                        Ok((RowKey::Draft(draft_id), col_idx))
                    } else {
                        Err("Load table columns before inserting a row".to_owned())
                    }
                }
                TabContent::Query(q) => {
                    let Some(res) = q.active_result_if_visible_mut() else {
                        return false;
                    };
                    match res.can_edit_target(engine, policy).map(|t| t.column_sources.clone()) {
                        Err(reason) => Err(reason),
                        Ok(sources) => {
                            let first_editable = sources.iter().position(Option::is_some);
                            if let Some(fallback_col) = first_editable {
                                let draft_id = res.staged.stage_insert_row_with_sources(&sources);
                                let col_idx = sources
                                    .iter()
                                    .position(|opt| {
                                        opt.as_ref()
                                            .is_some_and(|c| c.default_expr.is_none() && !c.is_primary_key)
                                    })
                                    .unwrap_or(fallback_col);
                                res.mark_staged_mutated();
                                res.commit_error = None;
                                res.fk_peek = None;
                                res.row_menu = None;
                                res.rebuild_diff_state(engine);
                                Ok((RowKey::Draft(draft_id), col_idx))
                            } else {
                                Err("Query result has no editable table columns to insert".to_owned())
                            }
                        }
                    }
                }
            }
        };
        match outcome {
            Ok((row_key, col_idx)) => self.begin_cell_edit(row_key, col_idx, tx),
            Err(reason) => {
                self.set_notice(reason, true);
                false
            }
        }
    }

    pub fn toggle_delete_row(&mut self, row: RowKey) {
        self.apply_grid_edit(row, GridEdit::ToggleDelete);
    }

    pub fn toggle_delete_selected_row(&mut self) {
        let row_key = self.active_session().and_then(|s| match &s.active_tab()?.content {
            TabContent::Table(t) => t.selection.row(),
            TabContent::Query(q) => q.active_result_if_visible().and_then(|res| res.selection.row()),
        });
        if let Some(rk) = row_key {
            self.toggle_delete_row(rk);
        }
    }

    pub fn open_staged_diff_drawer(&mut self) {
        let Some(session) = self.active_session_mut() else {
            return;
        };
        let engine = session.profile.engine;
        let Some(wtab) = session.active_tab_mut() else {
            return;
        };
        match &mut wtab.content {
            TabContent::Table(tab) => {
                tab.commit_error = None;
                tab.rebuild_diff_state();
                tab.diff_drawer_open = true;
            }
            TabContent::Query(q) => {
                if let Some(res) = q.active_result_if_visible_mut() {
                    res.commit_error = None;
                    res.rebuild_diff_state(engine);
                    res.diff_drawer_open = true;
                }
            }
        }
    }

    pub fn close_staged_diff_drawer(&mut self) {
        let Some(wtab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return;
        };
        match &mut wtab.content {
            TabContent::Table(tab) => tab.diff_drawer_open = false,
            TabContent::Query(q) => {
                if let Some(res) = q.active_result_if_visible_mut() {
                    res.diff_drawer_open = false;
                }
            }
        }
    }

    pub fn set_staged_diff_mode(&mut self, mode: DiffMode) {
        let Some(wtab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return;
        };
        match &mut wtab.content {
            TabContent::Table(tab) => tab.diff_state.set_mode(mode),
            TabContent::Query(q) => {
                if let Some(res) = q.active_result_if_visible_mut() {
                    res.diff_state.set_mode(mode);
                }
            }
        }
    }

    fn staged_discard_target(&self) -> Option<StagedDiscard> {
        let session = self.active_session()?;
        let tab = session.active_tab()?;
        let (result, staged_gen, count, source) = match &tab.content {
            TabContent::Table(t) if t.editing_cell.is_none() => (
                None, t.staged_gen, t.staged.change_count(), format!("“{}.{}”", t.schema, t.object_name),
            ),
            TabContent::Query(q) if !q.running => {
                let r = q.active_result_if_visible().filter(|r| r.editing_cell.is_none())?;
                (Some((q.result_gen, q.active_result)), r.staged_gen, r.staged.change_count(),
                    format!("Result {} of “{}”", q.active_result + 1, q.title))
            }
            _ => return None,
        };
        (count > 0).then_some(StagedDiscard { session_id: session.id, tab_id: tab.id, result, staged_gen, count, source })
    }

    pub(crate) fn request_staged_discard(&mut self, tx: &mut Tx) {
        self.commit_inline_cell_edit();
        if let Some(target) = self.staged_discard_target() {
            self.overlay = OverlayState::DiscardStaged(target);
            tx.focus_when_shown("discard-staged-cancel", true);
        }
    }

    pub(crate) fn confirm_staged_discard(&mut self) {
        let OverlayState::DiscardStaged(target) = &self.overlay else { return };
        let unchanged = self.staged_discard_target().as_ref() == Some(target);
        self.overlay = OverlayState::None;
        if unchanged {
            self.discard_staged_changes();
        } else {
            self.set_notice("Nothing was discarded. Review the current edits and try again.", true);
        }
    }

    pub fn discard_staged_changes(&mut self) {
        let blocked_reason = {
            let Some(session) = self.active_session_mut() else {
                return;
            };
            let engine = session.profile.engine;
            let db_switching = session.pending_db_switch_req.is_some();
            let Some(wtab) = session.active_tab_mut() else {
                return;
            };
            match &mut wtab.content {
                TabContent::Table(tab) => {
                    if tab.committing {
                        Some("Wait for staged changes commit to finish before discarding")
                    } else if db_switching {
                        Some("Wait for database switch to finish before discarding")
                    } else {
                        tab.clear_staged();
                        tab.editing_cell = None;
                        tab.commit_error = None;
                        tab.diff_drawer_open = false;
                        tab.rebuild_diff_state();
                        tab.apply_pending_page_if_clean();
                        None
                    }
                }
                TabContent::Query(q) if q.running => return,
                TabContent::Query(q) => {
                    let Some(res) = q.active_result_if_visible_mut() else {
                        return;
                    };
                    if res.committing {
                        Some("Wait for staged changes commit to finish before discarding")
                    } else if db_switching {
                        Some("Wait for database switch to finish before discarding")
                    } else {
                        res.clear_staged();
                        res.editing_cell = None;
                        res.commit_error = None;
                        res.diff_drawer_open = false;
                        res.rebuild_diff_state(engine);
                        res.apply_pending_statement_if_clean(engine);
                        None
                    }
                }
            }
        };
        if let Some(reason) = blocked_reason {
            self.set_notice(reason, true);
        } else {
            self.set_notice("Discarded staged changes", false);
        }
    }

    pub fn commit_staged_changes(&mut self) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let req_id = self.alloc_req_id();
        let dispatch = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            if session.pending_db_switch_req.is_some() {
                None
            } else {
                let engine = session.profile.engine;
                let policy = session.profile.safety;
                let connect_req_id = session.active_connect_req_id;
                let Some(tab_id) = session.active_tab else {
                    return;
                };
                let Some(wtab) = session.tab_mut(tab_id) else {
                    return;
                };
                match &mut wtab.content {
                    TabContent::Table(tab) => {
                        if tab.committing {
                            return;
                        }
                        if let Err(msg) = tab.can_edit_table(policy) {
                            tab.commit_error = Some(msg);
                            tab.diff_drawer_open = true;
                            return;
                        }
                        if let Err(msg) = evaluate_staged_commit_safety(policy) {
                            tab.commit_error = Some(msg);
                            return;
                        }
                        let Some(cols) = tab.columns().map(|c| c.to_vec()) else {
                            tab.commit_error = Some("Missing table columns metadata".to_owned());
                            return;
                        };
                        let batch = match tab
                            .staged
                            .build_commit_batch(engine, &tab.schema, &tab.object_name, &cols)
                        {
                            Ok(b) => b,
                            Err(err) => {
                                tab.commit_error = Some(err.to_string());
                                return;
                            }
                        };
                        tab.editing_cell = None;
                        tab.committing = true;
                        tab.commit_req_id = Some(req_id);
                        tab.commit_staged_gen = Some(tab.staged_gen);
                        tab.commit_error = None;
                        Some((tab_id, connect_req_id, batch))
                    }
                    TabContent::Query(q) if q.running => return,
                    TabContent::Query(q) => {
                        let Some(res) = q.active_result_if_visible_mut() else {
                            return;
                        };
                        if res.committing {
                            return;
                        }
                        let target = match res.can_edit_target(engine, policy) {
                            Ok(t) => t.clone(),
                            Err(msg) => {
                                res.commit_error = Some(msg);
                                res.diff_drawer_open = true;
                                return;
                            }
                        };
                        if let Err(msg) = evaluate_staged_commit_safety(policy) {
                            res.commit_error = Some(msg);
                            return;
                        }
                        let batch = match res.staged.build_commit_batch_with_sources(
                            engine,
                            &target.schema,
                            &target.table,
                            &target.column_sources,
                            &target.table_columns,
                        ) {
                            Ok(b) => b,
                            Err(err) => {
                                res.commit_error = Some(err.to_string());
                                return;
                            }
                        };
                        res.editing_cell = None;
                        res.committing = true;
                        res.commit_req_id = Some(req_id);
                        res.commit_staged_gen = Some(res.staged_gen);
                        res.commit_error = None;
                        Some((tab_id, connect_req_id, batch))
                    }
                }
            }
        };

        let Some((tab_id, connect_req_id, batch)) = dispatch else {
            if self
                .sessions
                .get(&session_id)
                .is_some_and(|s| s.pending_db_switch_req.is_some())
            {
                self.set_notice("Wait for database switch to finish before committing staged changes", true);
            }
            return;
        };
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::CommitStagedChanges {
                session_id,
                tab_id,
                req_id,
                connect_req_id,
                batch,
            });
        } else if let Some(session) = self.active_session_mut() {
            let engine = session.profile.engine;
            if let Some(wtab) = session.active_tab_mut() {
                match &mut wtab.content {
                    TabContent::Table(tab) => {
                        tab.committing = false;
                        tab.commit_req_id = None;
                        tab.commit_staged_gen = None;
                        tab.clear_staged();
                        tab.diff_drawer_open = false;
                        tab.rebuild_diff_state();
                    }
                    TabContent::Query(q) => {
                        if let Some(res) = q.active_result_if_visible_mut() {
                            res.committing = false;
                            res.commit_req_id = None;
                            res.commit_staged_gen = None;
                            res.clear_staged();
                            res.diff_drawer_open = false;
                            res.rebuild_diff_state(engine);
                        }
                    }
                }
            }
            self.set_notice("Committed staged changes", false);
        }
    }

    pub fn open_fk_peek(
        &mut self,
        anchor_key: String,
        fk: ForeignKeyRef,
        components: Vec<FkLookupComponent>,
    ) {
        self.open_fk_peek_choices(anchor_key, vec![(fk, components)]);
    }

    pub fn open_fk_peek_choices(
        &mut self,
        anchor_key: String,
        choices: Vec<(ForeignKeyRef, Vec<FkLookupComponent>)>,
    ) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let Some(engine) = self.sessions.get(&session_id).map(|s| s.profile.engine) else {
            return;
        };
        let valid_choices: Vec<(ForeignKeyRef, Vec<FkLookupComponent>)> = choices
            .into_iter()
            .filter(|(fk, comps)| build_fk_where_clause_for_engine(engine, fk, comps).is_some())
            .collect();
        let Some((fk, components)) = valid_choices.first().cloned() else {
            self.set_notice("Cannot peek unresolved or NULL foreign key", false);
            return;
        };
        let has_worker = self.worker.is_some();
        let req_id = has_worker.then(|| self.alloc_req_id());
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let connect_req_id = session.active_connect_req_id;
        let Some(tab_id) = session.active_tab else {
            return;
        };
        let Some(wtab) = session.tab_mut(tab_id) else {
            return;
        };
        let peek_state = FkPeekState {
            anchor_key,
            fk: fk.clone(),
            components: components.clone(),
            choices: valid_choices,
            req_id,
            loading: has_worker,
            result: None,
            error: (!has_worker).then(|| "Connect to a live database to load referenced rows.".to_owned()),
        };
        match &mut wtab.content {
            TabContent::Table(tab) => tab.fk_peek = Some(peek_state),
            TabContent::Query(q) => {
                let Some(res) = q.active_result_if_visible_mut() else {
                    return;
                };
                res.fk_peek = Some(peek_state);
            }
        }
        if let (Some(worker), Some(rid)) = (&self.worker, req_id) {
            worker.send(WorkerCmd::FetchFkPeek {
                session_id,
                tab_id,
                req_id: rid,
                connect_req_id,
                fk,
                components,
            });
        }
    }

    pub fn select_fk_peek_choice(&mut self, choice_idx: usize) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let Some(engine) = self.sessions.get(&session_id).map(|s| s.profile.engine) else {
            return;
        };
        let selected = self
            .sessions
            .get(&session_id)
            .and_then(SessionState::active_tab)
            .and_then(|wtab| match &wtab.content {
                TabContent::Table(t) => t.fk_peek.as_ref(),
                TabContent::Query(q) => q.active_result_if_visible().and_then(|r| r.fk_peek.as_ref()),
            })
            .and_then(|p| p.choices.get(choice_idx).cloned());
        let Some((fk, components)) = selected else {
            return;
        };
        if build_fk_where_clause_for_engine(engine, &fk, &components).is_none() {
            self.set_notice("Cannot peek unresolved or NULL foreign key", false);
            return;
        }
        let has_worker = self.worker.is_some();
        let req_id = has_worker.then(|| self.alloc_req_id());
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let connect_req_id = session.active_connect_req_id;
        let Some(tab_id) = session.active_tab else {
            return;
        };
        let Some(wtab) = session.tab_mut(tab_id) else {
            return;
        };
        let peek_opt = match &mut wtab.content {
            TabContent::Table(t) => t.fk_peek.as_mut(),
            TabContent::Query(q) => q.active_result_if_visible_mut().and_then(|r| r.fk_peek.as_mut()),
        };
        if let Some(peek) = peek_opt {
            peek.fk = fk.clone();
            peek.components = components.clone();
            peek.req_id = req_id;
            peek.loading = has_worker;
            peek.result = None;
            peek.error = (!has_worker).then(|| "Connect to a live database to load referenced rows.".to_owned());
        }
        if let (Some(worker), Some(rid)) = (&self.worker, req_id) {
            worker.send(WorkerCmd::FetchFkPeek {
                session_id,
                tab_id,
                req_id: rid,
                connect_req_id,
                fk,
                components,
            });
        }
    }

    pub fn close_fk_peek(&mut self) {
        let Some(wtab) = self.active_session_mut().and_then(SessionState::active_tab_mut) else {
            return;
        };
        match &mut wtab.content {
            TabContent::Table(tab) => tab.fk_peek = None,
            TabContent::Query(q) => {
                if let Some(res) = q.active_result_if_visible_mut() {
                    res.fk_peek = None;
                }
            }
        }
    }

    pub fn jump_to_foreign_key(
        &mut self,
        fk: ForeignKeyRef,
        components: Vec<FkLookupComponent>,
        tx: &mut Tx,
    ) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let Some(engine) = self.sessions.get(&session_id).map(|s| s.profile.engine) else {
            return;
        };
        let Some(where_clause) = build_fk_where_clause_for_engine(engine, &fk, &components) else {
            self.set_notice("Cannot follow unresolved or NULL foreign key", false);
            return;
        };
        self.close_fk_peek();
        let (existing_tab_id, existing_dirty) = self
            .sessions
            .get(&session_id)
            .and_then(|sess| {
                sess.tabs
                    .iter()
                    .find(|t| t.schema_and_name() == Some((fk.target_schema.as_str(), fk.target_table.as_str())))
                    .map(|t| (Some(t.id), t.as_table().is_some_and(|tt| tt.staged.has_changes() || tt.committing)))
            })
            .unwrap_or((None, false));

        if let (Some(dirty_tid), true) = (existing_tab_id, existing_dirty) {
            self.focus_dirty_table_tab(session_id, dirty_tid, tx);
            self.set_notice(
                "Commit or discard staged changes on target table before filtering by foreign key",
                true,
            );
            return;
        }

        let has_worker = self.worker.is_some();
        let page_req = has_worker.then(|| self.alloc_req_id());
        let struct_req = (has_worker && existing_tab_id.is_none()).then(|| self.alloc_req_id());

        let tab_id = if let Some(tid) = existing_tab_id {
            tid
        } else {
            self.alloc_tab_id()
        };

        let (connect_req_id, request) = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let connect_req_id = session.active_connect_req_id;
            if existing_tab_id.is_none() {
                let kind = session
                    .status
                    .as_connected()
                    .and_then(|c| {
                        c.objects
                            .iter()
                            .find(|o| o.schema == fk.target_schema && o.name == fk.target_table)
                            .map(|o| o.kind)
                    })
                    .unwrap_or(DbObjectKind::Table);
                session.tabs.push(WorkspaceTab::new_table(
                    tab_id,
                    engine,
                    fk.target_schema.clone(),
                    fk.target_table.clone(),
                    kind,
                    page_req,
                    struct_req,
                ));
            }
            if let ConnectionState::Connected(ref mut data) = session.status {
                data.selected_object = Some((fk.target_schema.clone(), fk.target_table.clone()));
            }
            session.active_tab = Some(tab_id);
            let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) else {
                return;
            };
            tab.view_mode = TableViewMode::Data;
            tab.filter_input = TextEdit::new(&where_clause);
            tab.filter_error = None;
            tab.clear_selection();
            tab.fk_peek = None;
            tab.auto_select_first_row = true;
            let request = PageRequest {
                filter_where: Some(where_clause),
                sort: None,
                offset: 0,
                ..tab.page_request()
            };
            tab.start_page(page_req, &request);
            (connect_req_id, request)
        };

        self.sync_window_title(tx);
        if let Some(worker) = &self.worker {
            if let Some(rid) = page_req {
                worker.send(WorkerCmd::FetchTablePage {
                    session_id,
                    tab_id,
                    req_id: rid,
                    connect_req_id,
                    request,
                });
            }
            if let Some(rid) = struct_req {
                worker.send(WorkerCmd::DescribeTable {
                    session_id,
                    tab_id,
                    req_id: rid,
                    connect_req_id,
                    schema: fk.target_schema,
                    table: fk.target_table,
                });
            }
        }
    }

    pub fn open_export_modal_for_active_tab(&mut self, tx: &mut Tx) -> bool {
        let Some(session) = self.active_session() else {
            return false;
        };
        let engine = session.profile.engine;
        let Some(tab) = session.active_tab() else {
            return false;
        };
        let modal = match &tab.content {
            TabContent::Table(t) => {
                let Some(page) = &t.page else {
                    self.set_notice("Load table rows before exporting", false);
                    return true;
                };
                if page.columns.is_empty() {
                    self.set_notice("No columns available to export", false);
                    return true;
                }
                ExportModalState {
                    engine,
                    source_label: format!("{}.{}", t.schema, t.object_name),
                    scope: ExportScope::Page { offset: page.offset },
                    excludes_staged_edits: t.staged.has_changes(),
                    schema: Some(t.schema.clone()),
                    table_name: TextEdit::new(&t.object_name),
                    columns: page.columns.clone(),
                    rows: page.rows.clone(),
                    format: ExportFormat::Csv,
                    exporting_req: None,
                }
            }
            TabContent::Query(q) => {
                let Some(res) = q.active_result_if_visible() else {
                    let message = if q.results.is_empty() {
                        "Run a query with tabular results before exporting"
                    } else {
                        "Select a query result to export rows"
                    };
                    self.set_notice(message, false);
                    return true;
                };
                if !res.statement.is_tabular() {
                    self.set_notice("Active statement has no tabular result to export", false);
                    return true;
                }
                if res.statement.columns.is_empty() {
                    self.set_notice("No columns available to export", false);
                    return true;
                }
                let (schema, table_name) = match res.edit_target() {
                    Some(t) => (Some(t.schema.clone()), t.table.clone()),
                    None => (None, "query_result".to_owned()),
                };
                ExportModalState {
                    engine,
                    source_label: q.title.clone(),
                    scope: ExportScope::Query { total_rows_seen: res.statement.total_rows_seen },
                    excludes_staged_edits: res.staged.has_changes(),
                    schema,
                    table_name: TextEdit::new(&table_name),
                    columns: res.statement.columns.clone(),
                    rows: res.statement.rows.clone(),
                    format: ExportFormat::Csv,
                    exporting_req: None,
                }
            }
        };
        self.overlay = OverlayState::Export(Box::new(modal));
        tx.focus_when_shown("export-save-btn", true);
        true
    }

    pub fn set_export_format(&mut self, format: ExportFormat) {
        if let OverlayState::Export(ref mut modal) = self.overlay {
            modal.format = format;
        }
    }

    pub fn copy_export_to_clipboard(&mut self, tx: &mut Tx) {
        let OverlayState::Export(ref modal) = self.overlay else {
            return;
        };
        let content = export_rows_for_engine(
            modal.engine,
            modal.format,
            modal.schema.as_deref(),
            &modal.table_name.text,
            &modal.columns,
            &modal.rows,
        );
        let row_count = modal.rows.len();
        let label = modal.format.label();
        let mime = match modal.format {
            ExportFormat::Csv => "text/csv",
            ExportFormat::Json => "application/json",
            ExportFormat::SqlInsert => "application/sql",
        };
        let offer = ClipboardOffer::new()
            .mime(mime, content.as_bytes().to_vec())
            .text(content);
        tx.copy_formats(offer);
        self.overlay = OverlayState::None;
        self.set_notice(format!("Copied {row_count} rows as {label}"), false);
    }

    pub fn save_export_to_file(&mut self, tx: &mut Tx) {
        let OverlayState::Export(ref modal) = self.overlay else {
            return;
        };
        if modal.exporting_req.is_some() {
            return;
        }
        let format = modal.format;
        let table_name = modal.table_name.text.clone();
        let filename = default_export_filename(&table_name, format);
        let options = FileDialogOptions {
            title: format!("Export as {}", format.label()),
            file_name: Some(filename),
            confirm_label: Some("Export".to_owned()),
            ..Default::default()
        }
        .filter(format.filter_name(), &[format.extension()]);

        tx.save_file(options, move |s: &mut Self, result, _| match result {
            Ok(Some(path)) => s.dispatch_export_to_file(path, format, table_name),
            Ok(None) => {}
            Err(err) => {
                s.set_notice(format!("Export dialog failed: {err}"), true);
            }
        });
    }

    pub fn dispatch_export_to_file(&mut self, path: PathBuf, format: ExportFormat, table_name: String) {
        if self.worker.is_some() {
            let (engine, schema, columns, rows) = {
                let OverlayState::Export(ref modal) = self.overlay else {
                    return;
                };
                if modal.exporting_req.is_some() {
                    return;
                }
                (
                    modal.engine,
                    modal.schema.clone(),
                    modal.columns.clone(),
                    modal.rows.clone(),
                )
            };
            let req_id = self.alloc_req_id();
            let cmd = WorkerCmd::ExportRows {
                req_id,
                path,
                engine,
                format,
                schema,
                table_name,
                columns,
                rows,
            };
            let unsent = match self.worker.as_ref() {
                Some(worker) => worker.try_send_returning(cmd),
                None => Some(cmd),
            };
            match unsent {
                None => {
                    if let OverlayState::Export(ref mut modal) = self.overlay {
                        modal.exporting_req = Some(req_id);
                    }
                    return;
                }
                Some(WorkerCmd::ExportRows {
                    path,
                    engine,
                    format,
                    schema,
                    table_name,
                    columns,
                    rows,
                    ..
                }) => {
                    let row_count = rows.len();
                    let content = export_rows_for_engine(
                        engine,
                        format,
                        schema.as_deref(),
                        &table_name,
                        &columns,
                        &rows,
                    );
                    let result = atomic_write_bytes(&path, content.as_bytes()).map_err(|e| e.to_string());
                    self.apply_export_result(None, path, row_count, result);
                    return;
                }
                Some(_) => return,
            }
        }
        let (row_count, content) = {
            let OverlayState::Export(ref modal) = self.overlay else {
                return;
            };
            if modal.exporting_req.is_some() {
                return;
            }
            (
                modal.rows.len(),
                export_rows_for_engine(
                    modal.engine,
                    format,
                    modal.schema.as_deref(),
                    &table_name,
                    &modal.columns,
                    &modal.rows,
                ),
            )
        };
        let result = atomic_write_bytes(&path, content.as_bytes()).map_err(|e| e.to_string());
        self.apply_export_result(None, path, row_count, result);
    }

    fn apply_export_result(
        &mut self,
        req_id: Option<RequestId>,
        path: PathBuf,
        row_count: usize,
        result: Result<(), String>,
    ) {
        match result {
            Ok(()) => {
                if req_id.is_none()
                    || matches!(&self.overlay, OverlayState::Export(m) if m.exporting_req == req_id)
                {
                    self.overlay = OverlayState::None;
                }
                self.set_notice_with_reveal(
                    format!("Exported {row_count} rows to {}", path.display()),
                    path,
                );
            }
            Err(err) => {
                if let OverlayState::Export(ref mut m) = self.overlay
                    && (req_id.is_none() || m.exporting_req == req_id)
                {
                    m.exporting_req = None;
                }
                self.set_notice(format!("Failed to write export file: {err}"), true);
            }
        }
    }

    pub fn run_active_query(&mut self, all: bool) -> bool {
        let Screen::Workspace(session_id) = self.screen else {
            return false;
        };
        struct ReadyQuery {
            tab_id: TabId,
            engine: DbEngine,
            sql_mode: SqlSessionMode,
            policy: SafetyPolicy,
            env: EnvTag,
            statements: Vec<String>,
            executed_sql_text: String,
            row_limit: Option<usize>,
        }
        let outcome = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return false;
            };
            let engine = session.profile.engine;
            let policy = session.profile.safety;
            let env = session.profile.env;
            let sql_mode = session.sql_mode();
            let is_connected = session.status.as_connected().is_some();
            let Some(tab_id) = session.active_tab else {
                return false;
            };
            let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut) else {
                return false;
            };
            if tab.running {
                return true;
            }
            if let Err(reason) = tab.check_rerun(engine) {
                self.set_notice(reason, true);
                return true;
            }
            if !is_connected {
                tab.batch_cancelled = false;
                tab.batch_error = Some("Database is not connected. Reconnect before running queries.".to_owned());
                tab.show_explain = false;
                return true;
            }

            let extracted = if all {
                statements_for_all(&tab.editor.text, engine, sql_mode.clone())
            } else {
                statements_for_current(&tab.editor, engine, sql_mode.clone())
            };

            let Some((statements, executed_sql_text)) = extracted else {
                self.set_notice("No SQL statement to execute", false);
                return true;
            };

            ReadyQuery {
                tab_id,
                engine,
                sql_mode,
                policy,
                env,
                statements,
                executed_sql_text,
                row_limit: tab.row_limit,
            }
        };

        let ReadyQuery {
            tab_id,
            engine,
            sql_mode,
            policy,
            env,
            statements,
            executed_sql_text,
            row_limit,
        } = outcome;

        match evaluate_sql_safety_for_engine_with_session_mode(
            engine,
            policy,
            env,
            &statements,
            sql_mode.clone(),
        ) {
            SafetyDecision::Allow => {
                self.dispatch_query_execution(
                    session_id,
                    tab_id,
                    statements,
                    executed_sql_text,
                    row_limit,
                    sql_mode,
                );
            }
            SafetyDecision::Block { reason, .. } => {
                if let Some(session) = self.sessions.get_mut(&session_id)
                    && let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut)
                {
                    tab.show_explain = false;
                    tab.batch_cancelled = false;
                    tab.batch_error = Some(format!("Blocked by {}: {reason}", policy.label()));
                }
                self.set_notice(reason, true);
            }
            decision @ SafetyDecision::RequireConfirmation { .. } => {
                self.show_safety_confirmation(
                    session_id,
                    tab_id,
                    decision,
                    PendingProtectedAction::ExecuteSql {
                        statements,
                        executed_sql_text,
                        row_limit,
                        approved_sql_mode: sql_mode,
                    },
                );
            }
        }
        true
    }

    pub fn run_active_query_explain(&mut self, analyze: bool) -> bool {
        let Screen::Workspace(session_id) = self.screen else {
            return false;
        };
        let has_inline_edit = self
            .sessions
            .get(&session_id)
            .and_then(SessionState::active_query_tab)
            .and_then(QueryTabState::active_result_if_visible)
            .is_some_and(|res| res.editing_cell.is_some());
        if has_inline_edit && !self.commit_inline_cell_edit() {
            return true;
        }
        struct ReadyExplain {
            tab_id: TabId,
            engine: DbEngine,
            sql_mode: SqlSessionMode,
            policy: SafetyPolicy,
            env: EnvTag,
            statement: String,
        }
        let ReadyExplain {
            tab_id,
            engine,
            sql_mode,
            policy,
            env,
            statement,
        } = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return false;
            };
            let engine = session.profile.engine;
            let policy = session.profile.safety;
            let env = session.profile.env;
            let sql_mode = session.sql_mode();
            let is_connected = session.status.as_connected().is_some();
            let Some(tab_id) = session.active_tab else {
                return false;
            };
            let source = if analyze {
                let Some(sql) = session.active_query_tab().and_then(|tab| tab.analyze_sql(session)) else {
                    self.set_notice(FRESH_EXPLAIN, true);
                    return true;
                };
                Some(sql.to_owned())
            } else {
                None
            };
            let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut) else {
                return false;
            };
            if tab.running || tab.explain_loading {
                return true;
            }
            if !is_connected {
                tab.explain_error = Some("Database is not connected. Reconnect before running EXPLAIN.".to_owned());
                tab.show_explain = true;
                return true;
            }
            let stmts = if let Some(sql) = source {
                vec![sql]
            } else if let Some((stmts, _)) = statements_for_current(&tab.editor, engine, sql_mode.clone()) {
                stmts
            } else {
                self.set_notice("Place cursor inside a SQL statement to explain", false);
                return true;
            };
            if stmts.len() > 1
                || stmts.first().is_some_and(|first| {
                    (engine == DbEngine::Mysql && mysql_slice_has_multiple_statements(first, sql_mode.mysql))
                        || (engine == DbEngine::Postgres
                            && postgres_slice_has_multiple_statements(
                                first,
                                sql_mode.pg_standard_conforming_strings(),
                            ))
                })
            {
                tab.explain_error = Some(
                    "EXPLAIN requires a single SQL statement; select or split a single statement before running EXPLAIN."
                        .to_owned(),
                );
                tab.show_explain = true;
                self.set_notice(
                    "EXPLAIN requires a single SQL statement; select or split one statement",
                    true,
                );
                return true;
            }
            let first = stmts.into_iter().next().unwrap_or_default();
            ReadyExplain {
                tab_id,
                engine,
                sql_mode,
                policy,
                env,
                statement: first,
            }
        };

        if analyze {
            let wrapped = vec![build_explain_sql_for_engine(engine, &statement, true)];
            match evaluate_sql_safety_for_engine_with_session_mode(
                engine,
                policy,
                env,
                &wrapped,
                sql_mode.clone(),
            ) {
                SafetyDecision::Allow => {}
                SafetyDecision::Block { reason, .. } => {
                    if let Some(session) = self.sessions.get_mut(&session_id)
                        && let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut)
                    {
                        tab.explain_error = Some(format!("Blocked by {}: {reason}", policy.label()));
                        tab.show_explain = true;
                    }
                    self.set_notice(reason, true);
                    return true;
                }
                decision @ SafetyDecision::RequireConfirmation { .. } => {
                    self.show_safety_confirmation(
                        session_id,
                        tab_id,
                        decision,
                        PendingProtectedAction::ExplainAnalyze {
                            statement,
                            approved_sql_mode: sql_mode,
                        },
                    );
                    return true;
                }
            }
        }

        self.dispatch_explain_execution(session_id, tab_id, statement, analyze, sql_mode);
        true
    }

    fn show_safety_confirmation(
        &mut self,
        session_id: SessionId,
        tab_id: TabId,
        decision: SafetyDecision,
        pending: PendingProtectedAction,
    ) {
        let SafetyDecision::RequireConfirmation { policy, env, reason, statements, is_destructive } = decision else {
            return;
        };
        let Some(session) = self.sessions.get(&session_id) else { return };
        let database = if session.profile.engine == DbEngine::Sqlite {
            Some(session.profile.endpoint_summary())
        } else {
            session.current_database_name()
                .filter(|db| !db.trim().is_empty())
                .or(session.implicit_database.as_deref())
                .map(str::to_owned)
        };
        self.overlay = OverlayState::SafetyConfirm(Box::new(SafetyConfirmModalState {
            connection_name: session.profile.name.clone(),
            database,
            session_id,
            connect_req_id: session.active_connect_req_id,
            tab_id,
            policy,
            env,
            reason,
            statements,
            is_destructive,
            destructive_ack: false,
            pending,
        }));
    }

    pub fn confirm_safety_modal(&mut self) {
        let OverlayState::SafetyConfirm(ref modal) = self.overlay else {
            return;
        };
        if modal.is_destructive && modal.env == EnvTag::Production && !modal.destructive_ack {
            self.set_notice("Confirm the Production destructive operation checkbox first", true);
            return;
        }
        let OverlayState::SafetyConfirm(modal) = std::mem::take(&mut self.overlay) else {
            return;
        };
        let approved_mode = match &modal.pending {
            PendingProtectedAction::ExecuteSql { approved_sql_mode, .. }
            | PendingProtectedAction::ExplainAnalyze { approved_sql_mode, .. }
            | PendingProtectedAction::RefreshQueryResult { approved_sql_mode, .. } => {
                approved_sql_mode.clone()
            }
        };
        let Some(session) = self.sessions.get(&modal.session_id) else {
            self.set_notice(
                "Connection closed before confirmation; re-run to execute",
                true,
            );
            return;
        };
        if session.active_connect_req_id != modal.connect_req_id
            || session.profile.safety != modal.policy
            || session.profile.env != modal.env
        {
            self.set_notice(
                "Connection or safety policy changed before confirmation; re-run to inspect under the current connection",
                true,
            );
            return;
        }
        if session.profile.engine == DbEngine::Mysql
            && session.mysql_quote_mode() != approved_mode.mysql
        {
            self.set_notice(
                "MySQL session mode changed before confirmation; re-run to inspect under the current mode",
                true,
            );
            return;
        }
        if session.profile.engine == DbEngine::Postgres
            && approved_mode.postgres.is_some()
            && session.postgres_session_mode() != approved_mode.postgres
        {
            self.set_notice(
                "PostgreSQL string escaping mode changed before confirmation; re-run to inspect under the current mode",
                true,
            );
            return;
        }
        match modal.pending {
            PendingProtectedAction::ExecuteSql {
                statements,
                executed_sql_text,
                row_limit,
                approved_sql_mode,
            } => {
                self.dispatch_query_execution(
                    modal.session_id,
                    modal.tab_id,
                    statements,
                    executed_sql_text,
                    row_limit,
                    approved_sql_mode,
                );
            }
            PendingProtectedAction::ExplainAnalyze {
                statement,
                approved_sql_mode,
            } => {
                let current = session.active_query_tab()
                    .filter(|tab| tab.tab_id == modal.tab_id && !tab.running)
                    .and_then(|tab| tab.analyze_sql(session));
                if current != Some(statement.as_str()) {
                    self.set_notice(FRESH_EXPLAIN, true);
                    return;
                }
                self.dispatch_explain_execution(
                    modal.session_id,
                    modal.tab_id,
                    statement,
                    true,
                    approved_sql_mode,
                );
            }
            PendingProtectedAction::RefreshQueryResult {
                result_idx,
                result_gen,
                sql,
                row_limit,
                approved_sql_mode,
            } => {
                let valid = session.status.as_connected().is_some()
                    && session
                        .tabs
                        .iter()
                        .find(|t| t.id == modal.tab_id)
                        .and_then(WorkspaceTab::as_query)
                        .filter(|q| !q.running && q.result_gen == result_gen)
                        .and_then(|q| q.results.get(result_idx))
                        .is_some_and(|res| {
                            res.statement.is_tabular()
                                && !res.refreshing
                                && !res.staged.has_changes()
                                && !res.committing
                                && res.statement.sql.trim() == sql
                        });
                if !valid {
                    self.set_notice(
                        "Query result changed before confirmation; refresh again to run under the current result",
                        true,
                    );
                    return;
                }
                self.dispatch_query_result_refresh(
                    modal.session_id,
                    modal.tab_id,
                    result_idx,
                    sql,
                    row_limit,
                    approved_sql_mode,
                );
            }
        }
    }

    fn dispatch_query_execution(
        &mut self,
        session_id: SessionId,
        tab_id: TabId,
        statements: Vec<String>,
        executed_sql_text: String,
        row_limit: Option<usize>,
        expected_sql_mode: SqlSessionMode,
    ) {
        let req_id = self.alloc_req_id();
        let global_record_history = self.record_query_history;
        let dispatch = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let engine = session.profile.engine;
            let connection_id = session.profile.id;
            let connection_name = session.profile.name.clone();
            let connect_req_id = session.active_connect_req_id;
            let database = session
                .status
                .as_connected()
                .and_then(|c| c.active_database.clone());
            let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut) else {
                return;
            };
            // A safety confirmation may have deferred dispatch.
            if tab.running {
                return;
            }
            if let Err(reason) = tab.check_rerun(engine) {
                self.set_notice(reason, true);
                return;
            }
            let record_history = tab.effective_record_history(global_record_history);
            tab.running = true;
            tab.cancelling = false;
            tab.active_req_id = Some(req_id);
            tab.elapsed_ms = 0;
            tab.batch_error = None;
            tab.batch_cancelled = false;
            tab.show_explain = false;
            tab.actions_menu.close();
            tab.limit_dropdown_open = false;
            (engine, connect_req_id, connection_id, connection_name, database, record_history)
        };

        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::ExecuteSql {
                session_id,
                tab_id,
                req_id,
                engine: dispatch.0,
                connect_req_id: dispatch.1,
                connection_id: dispatch.2,
                connection_name: dispatch.3,
                database: dispatch.4,
                statements,
                executed_sql_text,
                row_limit,
                record_history: dispatch.5,
                expected_sql_mode,
            });
        } else if let Some(tab) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.tab_mut(tab_id))
            .and_then(WorkspaceTab::as_query_mut)
        {
            tab.running = false;
            tab.active_req_id = None;
        }
    }

    fn dispatch_explain_execution(
        &mut self,
        session_id: SessionId,
        tab_id: TabId,
        statement: String,
        analyze: bool,
        expected_sql_mode: SqlSessionMode,
    ) {
        let req_id = self.alloc_req_id();
        let connect_req_id = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let cid = session.active_connect_req_id;
            let context = session.explain_context();
            let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut) else { return };
            if self.worker.is_some() {
                tab.explain_plan = None;
                tab.explain_context = context;
                tab.explain_loading = true;
                tab.explain_req_id = Some(req_id);
            }
            tab.explain_error = None;
            tab.show_explain = true;
            cid
        };
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::ExplainSql {
                session_id,
                tab_id,
                req_id,
                connect_req_id,
                statement,
                analyze,
                expected_sql_mode,
            });
        }
    }

    pub fn cancel_active_query(&mut self) -> bool {
        let Screen::Workspace(session_id) = self.screen else {
            return false;
        };
        let Some(tab) = self.active_session_mut().and_then(SessionState::active_query_tab_mut) else {
            return false;
        };
        if !tab.running {
            return false;
        }
        if !tab.cancelling {
            tab.cancelling = true;
            if let Some(req_id) = tab.active_req_id
                && let Some(worker) = &self.worker
            {
                worker.send(WorkerCmd::CancelQuery { session_id, req_id });
            }
        }
        true
    }

    pub fn open_save_query_modal(&mut self, tx: &mut Tx) -> bool {
        self.show_save_query(None, tx)
    }

    fn show_save_query(&mut self, close: Option<CloseRequest>, tx: &mut Tx) -> bool {
        let Some(session) = self.active_session() else { return false };
        let Some(tab) = session.active_query_tab() else { return false };
        if tab.saving || matches!(self.overlay, OverlayState::SaveQuery(_)) {
            return true;
        }
        let existing = tab.saved_query_id.and_then(|id| session.saved_queries.iter().find(|q| q.id == id));
        let quick_save = existing.is_some() && close.is_none();
        let needs_name = existing.is_none();
        self.overlay = OverlayState::SaveQuery(Box::new(SaveQueryModalState {
            session_id: session.id,
            tab_id: tab.tab_id,
            editing_id: existing.map(|q| q.id),
            name: TextEdit::new(existing.map_or(&tab.title, |q| &q.name)),
            folder: TextEdit::new(existing.and_then(|q| q.folder.as_deref()).unwrap_or_default()),
            scope_all_connections: existing.is_some_and(|q| q.connection_id.is_none()),
            sql: tab.editor.text.clone(),
            close,
            error: None,
        }));
        if quick_save {
            self.submit_save_query_modal(tx);
        } else {
            tx.focus_when_shown(if needs_name { "save-query-name" } else { "save-query-submit-btn" }, true);
        }
        true
    }

    pub(crate) fn cancel_save_query(&mut self, tx: &mut Tx) {
        let OverlayState::SaveQuery(modal) = &self.overlay else { return };
        tx.focus_when_shown_in(format!("sql-editor-{}", modal.tab_id.get()), "input", true);
        self.overlay = OverlayState::None;
    }

    pub(crate) fn discard_query_on_close(&mut self, tx: &mut Tx) {
        let OverlayState::SaveQuery(modal) = &mut self.overlay else { return };
        let Some(mut request) = modal.close.take() else { return };
        request.discarded.insert(modal.tab_id, std::mem::take(&mut modal.sql));
        self.overlay = OverlayState::None;
        self.resume_close(request, tx);
    }

    pub fn submit_save_query_modal(&mut self, tx: &mut Tx) {
        let OverlayState::SaveQuery(modal) = &mut self.overlay else { return };
        let name = modal.name.text.trim().to_owned();
        if name.is_empty() {
            modal.error = Some("Query name cannot be empty".to_owned());
            return;
        }
        let session_id = modal.session_id;
        let tab_id = modal.tab_id;
        let Some(session) = self.sessions.get_mut(&session_id) else { return };
        let session_connection_id = session.profile.id;
        let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut) else { return };
        if tab.saving {
            return;
        }
        let connection_id = (!modal.scope_all_connections).then_some(session_connection_id);
        let folder = non_empty_opt(&modal.folder.text);
        let sql = modal.sql.clone();
        let id = modal.editing_id;
        modal.error = None;
        if let Some(worker) = &self.worker {
            tab.saving = worker.try_send(WorkerCmd::SaveQuery {
                session_id, tab_id: Some(tab_id), session_connection_id, connection_id, id, folder, name, sql,
            });
            if !tab.saving {
                modal.error = Some("Could not save the query. The storage worker is unavailable.".to_owned());
            } else if modal.close.is_none() {
                self.overlay = OverlayState::None;
            }
        } else if self.in_memory {
            let saved = SavedQuery { id: id.unwrap_or_default(), connection_id, folder, name, sql, updated_at: chrono::Utc::now() };
            let mut saved_queries = session.saved_queries.clone();
            saved_queries.retain(|q| q.id != saved.id);
            saved_queries.insert(0, saved.clone());
            self.handle_worker_event(WorkerEvent::SavedQueryMutated {
                session_id,
                tab_id: Some(tab_id),
                saved: Some(saved),
                saved_queries,
                saved_queries_loaded: true,
                error: None,
            }, tx);
        } else {
            modal.error = Some("Could not save the query. The storage worker is unavailable.".to_owned());
        }
    }

    pub fn open_saved_query(&mut self, query_id: SavedQueryId, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let existing_tab = self.sessions.get(&session_id).and_then(|s| {
            s.tabs
                .iter()
                .find(|t| t.as_query().is_some_and(|q| q.saved_query_id == Some(query_id)))
                .map(|t| t.id)
        });
        if let Some(tab_id) = existing_tab {
            self.activate_tab(tab_id, tx);
            tx.focus_when_shown_in(format!("sql-editor-{}", tab_id.get()), "input", true);
            return;
        }
        let tab_id = self.alloc_tab_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let Some(saved) = session.saved_queries.iter().find(|q| q.id == query_id).cloned() else {
            return;
        };
        let tab = WorkspaceTab::new_query(tab_id, saved.name, saved.sql, Some(saved.id));
        session.tabs.push(tab);
        session.active_tab = Some(tab_id);
        self.flush_session_workspace_state(session_id);
        self.sync_window_title(tx);
        tx.focus_when_shown_in(format!("sql-editor-{}", tab_id.get()), "input", true);
    }

    pub fn open_history_entry(&mut self, entry_id: i64, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let tab_id = self.alloc_tab_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let Some(entry) = session.query_history.iter().find(|h| h.id == entry_id).cloned() else {
            return;
        };
        let seq = session.query_seq;
        session.query_seq += 1;
        let title = concise_sql_title(&entry.sql, seq);
        let tab = WorkspaceTab::new_query(tab_id, title, entry.sql, None);
        session.tabs.push(tab);
        session.active_tab = Some(tab_id);
        self.flush_session_workspace_state(session_id);
        self.sync_window_title(tx);
        tx.focus_when_shown_in(format!("sql-editor-{}", tab_id.get()), "input", true);
    }

    pub fn request_delete_saved_query(&mut self, id: SavedQueryId, tx: &mut Tx) {
        let Some(session) = self.active_session() else { return };
        let Some(query) = session.saved_queries.iter().find(|q| q.id == id) else { return };
        if self.sessions.values().flat_map(|s| &s.tabs).filter_map(WorkspaceTab::as_query)
            .any(|q| q.saved_query_id == Some(id) && q.saving)
        {
            self.set_notice("Wait for this query to finish saving before deleting it.", true);
            return;
        }
        let name = match &query.folder {
            Some(folder) => format!("{folder} / {}", query.name),
            None => query.name.clone(),
        };
        let scope = if query.connection_id.is_none() { "all connections" } else { &session.profile.name };
        let prompt = format!("Delete “{name}” from {scope}? Open tabs will keep their SQL as unsaved drafts.");
        self.overlay = OverlayState::DeleteFromLibrary { target: LibraryDeletion::SavedQuery(id), prompt, pending: false };
        tx.focus_when_shown("library-delete-cancel", true);
    }

    pub fn request_clear_history(&mut self, tx: &mut Tx) {
        let Some(session) = self.active_session().filter(|s| !s.query_history.is_empty()) else { return };
        let prompt = format!(
            "Permanently delete all query history for “{}” across all databases? This includes older entries and entries hidden by search.",
            session.profile.name
        );
        self.overlay = OverlayState::DeleteFromLibrary {
            target: LibraryDeletion::ConnectionHistory(session.profile.id), prompt, pending: false,
        };
        tx.focus_when_shown("library-delete-cancel", true);
    }

    pub(crate) fn cancel_library_deletion(&mut self) {
        if matches!(self.overlay, OverlayState::DeleteFromLibrary { pending: false, .. }) {
            self.overlay = OverlayState::None;
        }
    }

    pub fn confirm_library_deletion(&mut self) {
        let OverlayState::DeleteFromLibrary { target, pending, .. } = &mut self.overlay else { return };
        if *pending {
            return;
        }
        let target = *target;
        if let Some(worker) = &self.worker {
            *pending = worker.try_send(WorkerCmd::DeleteFromLibrary(target));
            if *pending {
                return;
            }
        } else if self.in_memory {
            self.finish_library_deletion(target, Ok(()));
            return;
        }
        self.finish_library_deletion(target, Err("Local query store is unavailable".to_owned()));
    }

    fn finish_library_deletion(&mut self, target: LibraryDeletion, result: Result<(), String>) {
        if matches!(self.overlay, OverlayState::DeleteFromLibrary { target: current, .. } if current == target) {
            self.overlay = OverlayState::None;
        }
        if let Err(error) = result {
            let action = match target {
                LibraryDeletion::SavedQuery(_) => "delete saved query",
                LibraryDeletion::ConnectionHistory(_) => "clear connection history",
            };
            self.set_notice(format!("Could not {action}: {error}"), true);
            return;
        }
        match target {
            LibraryDeletion::ConnectionHistory(id) => {
                for session in self.sessions.values_mut().filter(|s| s.profile.id == id) {
                    session.query_history.clear();
                }
            }
            LibraryDeletion::SavedQuery(id) => {
                let mut affected_sessions = Vec::new();
                for session in self.sessions.values_mut() {
                    session.saved_queries.retain(|q| q.id != id);
                    let mut detached = false;
                    for tab in session.tabs.iter_mut().filter_map(WorkspaceTab::as_query_mut) {
                        if tab.saved_query_id == Some(id) {
                            tab.saved_query_id = None;
                            tab.saved_snapshot.clear();
                            detached = true;
                        }
                    }
                    if detached {
                        affected_sessions.push(session.id);
                    }
                }
                for sid in affected_sessions {
                    self.flush_session_workspace_state(sid);
                }
            }
        }
    }

    pub fn reload_workspace(&mut self) {
        self.clear_active_session_menus();
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        let req_id = self.alloc_req_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let active_schema = session
            .status
            .as_connected()
            .and_then(|c| c.active_schema.clone());
        let connect_req_id = session.active_connect_req_id;
        session.latest_req_id = req_id;
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::ReloadWorkspace {
                session_id,
                req_id,
                connect_req_id,
                active_schema,
            });
        }
    }

    pub fn apply_updated_profile_to_active_session(&mut self, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        self.apply_updated_profile_to_session(session_id, None, tx);
    }

    pub fn apply_updated_profile_to_session(
        &mut self,
        session_id: SessionId,
        explicit_password: Option<String>,
        tx: &mut Tx,
    ) {
        let Some((conn_id, dirty_tab_id, old_profile_db, old_cur_db)) = self.sessions.get(&session_id).map(|session| {
            (
                session.profile.id,
                session.first_dirty_table_tab_id(),
                session.profile.database.clone(),
                session.current_database_name().map(str::to_owned),
            )
        }) else {
            return;
        };
        if let Some(dirty_tab_id) = dirty_tab_id {
            self.switch_to_session(session_id, tx);
            self.focus_dirty_table_tab(session_id, dirty_tab_id, tx);
            self.set_notice(
                "Commit or discard staged edits before connecting to the updated target.",
                true,
            );
            return;
        }
        let Some(profile) = self.connections.iter().find(|c| c.id == conn_id).cloned() else {
            return;
        };
        let target_db = if profile.database != old_profile_db {
            profile.database.clone()
        } else {
            old_cur_db.or_else(|| profile.database.clone())
        };
        if profile.engine != DbEngine::Sqlite
            && profile.password_mode == PasswordMode::AskEveryTime
            && explicit_password.is_none()
        {
            self.overlay = OverlayState::PasswordPrompt(PasswordPromptState {
                session_id: Some(session_id),
                connection_id: conn_id,
                connection_name: profile.name,
                database_override: target_db,
                preferred_schema: None,
                apply_profile: true,
                password: TextEdit::new(""),
                error: None,
            });
            tx.focus_when_shown("password-prompt-input", true);
            return;
        }
        self.flush_session_workspace_state(session_id);
        let req_id = self.alloc_req_id();
        let mut session = SessionState::new(session_id, profile.clone(), req_id);
        session.target_database = target_db.clone();
        session.session_password = explicit_password.clone();
        self.insert_session(session);
        self.restore_session_workspace_state(session_id);
        self.rail_context_menu = None;
        self.rail_hovered_session = None;
        self.screen = Screen::Workspace(session_id);
        self.overlay = OverlayState::None;
        self.sync_window_title(tx);
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::LoadQueryLibrary {
                session_id,
                connection_id: conn_id,
            });
            worker.send(WorkerCmd::Connect {
                session_id,
                req_id,
                profile,
                prompt_password: explicit_password,
                database: target_db,
                preferred_schema: None,
            });
        }
    }

    pub fn reconnect_active(&mut self, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        self.reconnect_session(session_id, tx);
    }

    pub fn reconnect_session(&mut self, session_id: SessionId, tx: &mut Tx) {
        if let Some(session) = self.sessions.get(&session_id)
            && self
                .pending_profile_save
                .as_ref()
                .is_some_and(|p| p.profile.id == session.profile.id)
        {
            self.set_notice(
                "Wait for the pending profile save to finish before reconnecting",
                true,
            );
            return;
        }
        let req_id = self.alloc_req_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let ctx = session.current_reconnect_context();
        let active_db = ctx
            .active_database
            .or_else(|| session.profile.database.clone());
        let preferred_schema = ctx.active_schema;
        let profile = session.profile.clone();
        let pw = session.session_password.clone();
        let prompt_for_out_of_sync_keychain = session.profile_out_of_sync
            && profile.engine != DbEngine::Sqlite
            && profile.password_mode == PasswordMode::Keychain
            && pw.is_none();
        if prompt_for_out_of_sync_keychain
            || (profile.engine != DbEngine::Sqlite
                && profile.password_mode == PasswordMode::AskEveryTime
                && pw.is_none())
        {
            let conn_id = profile.id;
            let name = profile.name.clone();
            let error = prompt_for_out_of_sync_keychain.then(|| {
                "Profile settings changed; enter password to reconnect to the previous target, or click Apply Profile."
                    .to_owned()
            });
            self.overlay = OverlayState::PasswordPrompt(PasswordPromptState {
                session_id: Some(session_id),
                connection_id: conn_id,
                connection_name: name,
                database_override: active_db,
                preferred_schema,
                apply_profile: false,
                password: TextEdit::new(""),
                error,
            });
            tx.focus_when_shown("password-prompt-input", true);
            return;
        }
        session.latest_req_id = req_id;
        session.active_connect_req_id = req_id;
        session.pending_db_switch_req = None;
        session.set_status(ConnectionState::Reconnecting);
        if self.screen == Screen::Workspace(session_id) {
            self.sync_window_title(tx);
        }
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::Connect {
                session_id,
                req_id,
                profile,
                prompt_password: pw,
                database: active_db,
                preferred_schema,
            });
        }
    }

    pub fn disconnect_active(&mut self, tx: &mut Tx) {
        let Screen::Workspace(session_id) = self.screen else {
            return;
        };
        self.disconnect_session(session_id, tx);
    }

    pub fn disconnect_session(&mut self, session_id: SessionId, tx: &mut Tx) {
        self.flush_session_workspace_state(session_id);
        let req_id = self.alloc_req_id();
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        session.latest_req_id = req_id;
        session.active_connect_req_id = req_id;
        session.pending_db_switch_req = None;
        session.set_status(ConnectionState::Disconnected { reason: None });
        session.session_password = None;
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::Disconnect { session_id });
        }
        if self.screen == Screen::Workspace(session_id) {
            self.sync_window_title(tx);
        }
    }

    pub fn close_session(&mut self, session_id: SessionId, tx: &mut Tx) {
        self.resume_close(CloseRequest::new(CloseTarget::Session(session_id)), tx);
    }

    fn remove_session(&mut self, session_id: SessionId, tx: &mut Tx) {
        if !self.sessions.contains_key(&session_id) {
            return;
        }
        let next_active = self.sessions.get_index_of(&session_id).and_then(|idx| {
            self.sessions.get_index(idx + 1)
                .or_else(|| idx.checked_sub(1).and_then(|prev| self.sessions.get_index(prev)))
                .map(|(&id, _)| id)
        });
        let was_active = self.screen == Screen::Workspace(session_id);
        if was_active && let Some(next_sid) = next_active {
            self.sync_pane_layout(Some(session_id), next_sid);
        }
        self.flush_session_workspace_state(session_id);
        if let Some(worker) = &self.worker {
            worker.send(WorkerCmd::Disconnect { session_id });
        }
        self.sessions.shift_remove(&session_id);
        if self.rail_hovered_session == Some(session_id) {
            self.rail_hovered_session = None;
        }
        if self.rail_context_menu.is_some_and(|(ctx_sid, _)| ctx_sid == session_id) {
            self.rail_context_menu = None;
        }
        let clear_overlay = match &self.overlay {
            OverlayState::PasswordPrompt(p) => p.session_id == Some(session_id),
            OverlayState::SaveQuery(m) => m.session_id == session_id,
            OverlayState::DiscardStaged(target) => target.session_id == session_id,
            OverlayState::SafetyConfirm(m) => m.session_id == session_id,
            _ => false,
        };
        if clear_overlay {
            self.overlay = OverlayState::None;
        }
        if was_active {
            self.screen = next_active.map_or(Screen::Launcher, Screen::Workspace);
        }
        self.sync_window_title(tx);
    }

    pub fn close_active_session(&mut self, tx: &mut Tx) {
        if let Screen::Workspace(session_id) = self.screen {
            self.close_session(session_id, tx);
        }
    }

    pub fn cycle_session(&mut self, delta: isize, tx: &mut Tx) {
        let len = self.sessions.len();
        if len <= 1 {
            return;
        }
        let index = match self.screen {
            Screen::Workspace(id) => self.sessions.get_index_of(&id)
                .map_or(0, |i| (i as isize + delta).rem_euclid(len as isize) as usize),
            Screen::Launcher => 0,
        };
        self.switch_to_session(self.sessions[index].id, tx);
    }

    pub fn open_picker(&mut self, kind: PickerKind, tx: &mut Tx) {
        if kind != PickerKind::Connection {
            let Some(session) = self.active_session() else {
                return;
            };
            if session.status.as_connected().is_none() {
                return;
            }
            if kind == PickerKind::Database && !session.profile.engine.supports_multi_database() {
                return;
            }
            if kind == PickerKind::QuickJump
                && session
                    .status
                    .as_connected()
                    .and_then(|c| c.active_database.as_ref())
                    .is_none()
            {
                return;
            }
        }
        self.overlay = OverlayState::Picker(PickerState::new(kind));
        tx.focus_when_shown("picker-search", true);
    }

    pub fn apply_worker_events(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        let update_events = self
            .update_bridge
            .as_ref()
            .map(UpdateBridge::drain_events)
            .unwrap_or_default();
        for event in update_events {
            self.handle_update_event(event, tx);
            changed = true;
        }

        let events = self
            .worker
            .as_ref()
            .map(WorkerBridge::drain_events)
            .unwrap_or_default();
        if !events.is_empty() {
            for event in events {
                self.handle_worker_event(event, tx);
            }
            changed = true;
        }
        changed
    }

    fn handle_update_event(&mut self, event: UpdateHostEvent, tx: &mut Tx) {
        match event {
            UpdateHostEvent::Changed(mut snapshot) => {
                // Preference changes can resend the updater's last, pre-quit snapshot.
                if matches!(snapshot.status, UpdateStatus::Installing { .. })
                    && matches!(self.update.snapshot.status, UpdateStatus::Failed(UpdateFailure::Relaunch { .. }))
                {
                    snapshot.status = self.update.snapshot.status.clone();
                }
                if update_version_key(&self.update.snapshot.status)
                    != update_version_key(&snapshot.status)
                {
                    self.update.notes_expanded = false;
                    self.update.dismissed_os_warning = false;
                }
                if self.update.manual_check_pending
                    && let Some((msg, is_err)) = manual_check_notice(&snapshot.status)
                {
                    self.update.manual_check_pending = false;
                    self.set_notice(msg, is_err);
                }
                self.update.snapshot = snapshot;
            }
            UpdateHostEvent::OpenUrl(url) => {
                if tx.open_url(&url).is_err() {
                    self.set_notice(format!("Could not open browser for {url}"), true);
                }
            }
            UpdateHostEvent::Quit => {
                tx.request_quit_with_reason(QuitReason::Update);
            }
            UpdateHostEvent::RestartFailed(message) => {
                self.set_notice(message, true);
            }
        }
    }

    fn handle_session_disconnected(
        &mut self,
        session_id: SessionId,
        connect_req_id: RequestId,
        error: tb_core::DbError,
        tx: &mut Tx,
    ) {
        let prompt_info = {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                return;
            };
            if session.active_connect_req_id != connect_req_id {
                return;
            }
            if matches!(
                session.status,
                ConnectionState::Disconnected { .. } | ConnectionState::Failed(_)
            ) {
                return;
            }
            if error.is_auth_failure() && session.profile.password_mode == PasswordMode::AskEveryTime {
                let ctx = session.current_reconnect_context();
                session.session_password = None;
                session.set_status(ConnectionState::Disconnected {
                    reason: Some(error.to_string()),
                });
                Some((
                    session.profile.id,
                    session.profile.name.clone(),
                    ctx.active_database.or_else(|| session.profile.database.clone()),
                    ctx.active_schema,
                ))
            } else {
                session.set_status(ConnectionState::Disconnected {
                    reason: Some(error.to_string()),
                });
                None
            }
        };

        if let Some((conn_id, name, db, schema)) = prompt_info {
            self.overlay = OverlayState::PasswordPrompt(PasswordPromptState {
                session_id: Some(session_id),
                connection_id: conn_id,
                connection_name: name,
                database_override: db,
                preferred_schema: schema,
                apply_profile: false,
                password: TextEdit::new(""),
                error: Some(error.to_string()),
            });
            tx.focus_when_shown("password-prompt-input", true);
        }

        if self.screen == Screen::Workspace(session_id) {
            self.sync_window_title(tx);
        }
    }

    fn handle_worker_event(&mut self, event: WorkerEvent, tx: &mut Tx) {
        match event {
            WorkerEvent::Connected {
                session_id,
                req_id,
                server_info,
                mysql_quote_mode,
                mysql_grid_quote_mode,
                postgres_session_mode,
                databases,
                active_database,
                schemas,
                active_schema,
                objects,
                logs,
            } => {
                let mut page_reloads: Vec<(TabId, PageRequest, RequestId)> = Vec::new();
                let mut struct_reloads: Vec<(TabId, String, String, RequestId)> = Vec::new();
                let (conn_id, engine, need_workspace_restore) = {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    if session.active_connect_req_id != req_id {
                        return;
                    }
                    session.latest_req_id = req_id;
                    session.pending_db_switch_req = None;
                    append_logs(&mut session.console_entries, logs);

                    let restored_selected = session
                        .reconnect_context
                        .selected_object
                        .clone()
                        .filter(|(s, n)| objects.iter().any(|o| o.schema == *s && o.name == *n));

                    session.target_database = active_database.clone();
                    session.implicit_database = (active_database.is_none() && !server_info.current_database.trim().is_empty())
                        .then_some(server_info.current_database);
                    session.set_status(ConnectionState::Connected(Box::new(ConnectedData {
                        server_version: server_info.version,
                        mode_seq: 0,
                        mysql_quote_mode,
                        mysql_grid_quote_mode,
                        postgres_session_mode,
                        databases,
                        active_database: active_database.clone(),
                        schemas,
                        active_schema,
                        objects,
                        expanded_columns: HashMap::new(),
                        selected_object: restored_selected,
                    })));
                    let need_restore = session.workspace_scope.is_none()
                        && workspace_scope_key(session.profile.engine, active_database.as_deref()).is_some();
                    (session.profile.id, session.profile.engine, need_restore)
                };
                if need_workspace_restore && workspace_scope_key(engine, active_database.as_deref()).is_some() {
                    self.restore_session_workspace_state(session_id);
                }

                let mut persisted_conn_change = false;
                if let Some(profile) = self.connections.iter_mut().find(|c| c.id == conn_id) {
                    profile.last_connected_at = Some(chrono::Utc::now());
                    persisted_conn_change = true;
                }
                if persisted_conn_change
                    && self.store_load_error.is_none()
                    && self.pending_profile_save.is_none()
                    && self.pending_profile_delete.is_none()
                    && let Err(err) = self.persist_connections()
                {
                    self.set_notice(
                        format!("Connected, but failed to update connection metadata on disk: {err}"),
                        true,
                    );
                }

                if active_database.is_some() && self.worker.is_some() {
                    let mut req_ids_needed = Vec::new();
                    if let Some(session) = self.sessions.get(&session_id) {
                        let active_tab_id = session.active_tab;
                        for tab in &session.tabs {
                            if let TabContent::Table(t) = &tab.content {
                                let is_active = Some(tab.id) == active_tab_id;
                                let reload_table = t.reload_on_reconnect && !t.staged.has_changes();
                                let need_page =
                                    (reload_table || (is_active && t.page.is_none())) && !t.page_loading;
                                let need_struct =
                                    (is_active || reload_table) && t.structure.is_none() && !t.structure_loading;
                                if need_page || need_struct {
                                    req_ids_needed.push((tab.id, need_page, need_struct));
                                }
                            }
                        }
                    }

                    let mut allocated = Vec::with_capacity(req_ids_needed.len());
                    for (tab_id, need_page, need_struct) in req_ids_needed {
                        let p_req = need_page.then(|| self.alloc_req_id());
                        let s_req = need_struct.then(|| self.alloc_req_id());
                        allocated.push((tab_id, p_req, s_req));
                    }

                    if let Some(session) = self.sessions.get_mut(&session_id) {
                        for (tab_id, p_req, s_req) in allocated {
                            if let Some(t) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) {
                                if let Some(rid) = p_req {
                                    let request = t.page_request();
                                    t.start_page(Some(rid), &request);
                                    t.reload_on_reconnect = false;
                                    page_reloads.push((tab_id, request, rid));
                                }
                                if let Some(rid) = s_req {
                                    t.structure_loading = true;
                                    t.structure_error = None;
                                    t.latest_structure_req = Some(rid);
                                    struct_reloads.push((
                                        tab_id,
                                        t.schema.clone(),
                                        t.object_name.clone(),
                                        rid,
                                    ));
                                }
                                if t.commit_error.as_deref() == Some("database session is disconnected") {
                                    t.commit_error = None;
                                }
                            }
                        }
                        if let Some(q) = session.active_query_tab_mut() {
                            if q.batch_error.as_deref().is_some_and(|e| {
                                e == "database session is disconnected"
                                    || e == "Disconnected from database"
                                    || e.starts_with("Database is not connected.")
                            }) {
                                q.batch_error = None;
                            }
                            if q.explain_error.as_deref().is_some_and(|e| {
                                e == "database session is disconnected"
                                    || e == "Disconnected from database"
                                    || e.starts_with("Database is not connected.")
                            }) {
                                q.explain_error = None;
                            }
                        }
                    }
                }

                if let Some(worker) = &self.worker {
                    for (tab_id, request, page_req) in page_reloads {
                        worker.send(WorkerCmd::FetchTablePage {
                            session_id,
                            tab_id,
                            req_id: page_req,
                            connect_req_id: req_id,
                            request,
                        });
                    }
                    for (tab_id, schema, table, struct_req) in struct_reloads {
                        worker.send(WorkerCmd::DescribeTable {
                            session_id,
                            tab_id,
                            req_id: struct_req,
                            connect_req_id: req_id,
                            schema,
                            table,
                        });
                    }
                }

                if self.screen == Screen::Workspace(session_id) {
                    self.sync_window_title(tx);
                }
            }

            WorkerEvent::ConnectFailed {
                session_id,
                req_id,
                error,
            } => {
                let prompt_info = {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    if session.active_connect_req_id != req_id {
                        return;
                    }
                    session.pending_db_switch_req = None;
                    if error.is_auth_failure() && session.profile.password_mode == PasswordMode::AskEveryTime {
                        let ctx = session.current_reconnect_context();
                        session.session_password = None;
                        session.set_status(ConnectionState::Disconnected {
                            reason: Some(error.to_string()),
                        });
                        Some((
                            session.profile.id,
                            session.profile.name.clone(),
                            ctx.active_database.or_else(|| session.profile.database.clone()),
                            ctx.active_schema,
                        ))
                    } else {
                        session.set_status(ConnectionState::Failed(error.to_string()));
                        None
                    }
                };
                if let Some((conn_id, name, db, schema)) = prompt_info {
                    self.overlay = OverlayState::PasswordPrompt(PasswordPromptState {
                        session_id: Some(session_id),
                        connection_id: conn_id,
                        connection_name: name,
                        database_override: db,
                        preferred_schema: schema,
                        apply_profile: false,
                        password: TextEdit::new(""),
                        error: Some(error.to_string()),
                    });
                    tx.focus_when_shown("password-prompt-input", true);
                }
                if self.screen == Screen::Workspace(session_id) {
                    self.sync_window_title(tx);
                }
            }

            WorkerEvent::SessionDisconnected {
                session_id,
                connect_req_id,
                error,
            } => {
                self.handle_session_disconnected(session_id, connect_req_id, error, tx);
            }

            WorkerEvent::SchemasAndObjectsLoaded {
                session_id,
                req_id,
                is_db_switch,
                server_version,
                mysql_quote_mode,
                mysql_grid_quote_mode,
                postgres_session_mode,
                databases,
                active_database,
                schemas,
                active_schema,
                objects,
                logs,
            } => {
                let flush_prev_scope = self.sessions.get(&session_id).is_some_and(|session| {
                    let matches_pending = session.pending_db_switch_req == Some(req_id);
                    let valid = if is_db_switch {
                        matches_pending || req_id.get() > session.active_connect_req_id.get()
                    } else {
                        session.latest_req_id == req_id
                            && matches!(session.status, ConnectionState::Connected(_))
                    };
                    let db_changed = is_db_switch
                        || session
                            .status
                            .as_connected()
                            .and_then(|c| c.active_database.as_deref())
                            != Some(active_database.as_str());
                    valid
                        && db_changed
                        && session
                            .workspace_scope
                            .as_deref()
                            .is_some_and(|old| old != active_database.as_str())
                });
                if flush_prev_scope {
                    self.flush_session_workspace_state(session_id);
                }
                let mut clear_password_prompt = false;
                let mut restore_workspace = false;
                let in_current_screen = {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    let matches_pending = session.pending_db_switch_req == Some(req_id);
                    if is_db_switch {
                        if !matches_pending && req_id.get() <= session.active_connect_req_id.get() {
                            return;
                        }
                        if matches_pending {
                            session.pending_db_switch_req = None;
                        }
                        session.active_connect_req_id = req_id;
                        session.latest_req_id = req_id;
                        clear_password_prompt = true;
                    } else if session.latest_req_id != req_id
                        || !matches!(session.status, ConnectionState::Connected(_))
                    {
                        return;
                    }
                    append_logs(&mut session.console_entries, logs);
                    let db_changed = is_db_switch
                        || session
                            .status
                            .as_connected()
                            .and_then(|c| c.active_database.as_deref())
                            != Some(active_database.as_str());
                    session.target_database = Some(active_database.clone());
                    if let ConnectionState::Connected(ref mut data) = session.status {
                        if let Some(version) = server_version {
                            data.server_version = version;
                        }
                        if is_db_switch {
                            data.mode_seq = 0;
                            if session.profile.engine == DbEngine::Mysql {
                                data.mysql_quote_mode = mysql_quote_mode;
                                data.mysql_grid_quote_mode = mysql_grid_quote_mode;
                            } else if session.profile.engine == DbEngine::Postgres {
                                data.postgres_session_mode = postgres_session_mode;
                            }
                        }
                        data.databases = databases;
                        data.active_database = Some(active_database);
                        data.schemas = schemas;
                        data.active_schema = active_schema;
                        data.objects = objects;
                        data.expanded_columns.clear();
                        if db_changed {
                            data.selected_object = None;
                        }
                    } else if is_db_switch {
                        session.set_status(ConnectionState::Connected(Box::new(ConnectedData {
                            server_version: server_version.unwrap_or_default(),
                            mode_seq: 0,
                            mysql_quote_mode,
                            mysql_grid_quote_mode,
                            postgres_session_mode,
                            databases,
                            active_database: Some(active_database),
                            schemas,
                            active_schema,
                            objects,
                            expanded_columns: HashMap::new(),
                            selected_object: None,
                        })));
                    }
                    if db_changed {
                        session.tabs.retain(|t| matches!(t.content, TabContent::Query(_)));
                        if let Some(active) = session.active_tab
                            && !session.tabs.iter().any(|t| t.id == active)
                        {
                            session.active_tab = session.tabs.last().map(|t| t.id);
                        }
                        session.tab_drag = TabDragState::new();
                        restore_workspace = true;
                    }
                    self.screen == Screen::Workspace(session_id)
                };
                if restore_workspace {
                    self.restore_session_workspace_state(session_id);
                }
                if clear_password_prompt
                    && matches!(
                        &self.overlay,
                        OverlayState::PasswordPrompt(prompt) if prompt.session_id == Some(session_id)
                    )
                {
                    self.overlay = OverlayState::None;
                }
                if in_current_screen {
                    self.sync_window_title(tx);
                }
            }

            WorkerEvent::ObjectsLoaded {
                session_id,
                req_id,
                schema,
                objects,
                logs,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                if session.latest_req_id != req_id {
                    return;
                }
                append_logs(&mut session.console_entries, logs);
                if let ConnectionState::Connected(ref mut data) = session.status
                    && data.active_schema.as_deref() == Some(&schema)
                {
                    data.objects = objects;
                }
            }

            WorkerEvent::ColumnsLoaded {
                session_id,
                req_id,
                schema,
                object,
                columns,
                logs,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                if let ConnectionState::Connected(ref mut data) = session.status
                    && let std::collections::hash_map::Entry::Occupied(mut entry) =
                        data.expanded_columns.entry((schema, object))
                    && matches!(entry.get(), ColumnLoadState::Loading(pending) if *pending == req_id)
                {
                    append_logs(&mut session.console_entries, logs);
                    match columns {
                        Ok(cols) => {
                            entry.insert(ColumnLoadState::Loaded(cols));
                        }
                        Err(tb_core::DbError::Disconnected) => {
                            entry.remove();
                        }
                        Err(err) => {
                            entry.insert(ColumnLoadState::Error(err.to_string()));
                        }
                    }
                }
            }

            WorkerEvent::TablePageLoaded {
                session_id,
                tab_id,
                req_id,
                result,
                logs,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                append_logs(&mut session.console_entries, logs);
                let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) else {
                    return;
                };
                if tab.latest_page_req != Some(req_id) {
                    return;
                }
                tab.page_loading = false;
                match result {
                    Ok(page) => {
                        let preserve_staged = tab.committing || tab.staged.has_changes();
                        let can_populate_initial_page_around_inserts = tab.page.is_none()
                            && tab.staged.updates.is_empty()
                            && tab.staged.deletes.is_empty()
                            && !tab.committing;
                        if preserve_staged && !can_populate_initial_page_around_inserts {
                            tab.pending_page = Some(page);
                            tab.page_error = None;
                            tab.reload_on_reconnect = false;
                        } else {
                            tab.apply_page(page, !preserve_staged);
                        }
                    }
                    Err(err) => {
                        let filter_failed = tab.filter_pending();
                        tab.requested_page = None;
                        tab.pending_page = None;
                        tab.auto_select_first_row = false;
                        tab.reload_on_reconnect = matches!(err, DbError::Disconnected);
                        if filter_failed {
                            tab.filter_error = Some(FilterError::Details(err.to_string()));
                        } else if !tab.reload_on_reconnect {
                            tab.page_error = Some(err.to_string());
                        }
                    }
                }
            }

            WorkerEvent::TableStructureLoaded {
                session_id,
                tab_id,
                req_id,
                result,
                logs,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                append_logs(&mut session.console_entries, logs);
                let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_table_mut) else {
                    return;
                };
                if tab.latest_structure_req != Some(req_id) {
                    return;
                }
                tab.structure_loading = false;
                match result {
                    Ok(structure) => {
                        tab.structure = Some(structure);
                        tab.structure_error = None;
                    }
                    Err(err) => {
                        if matches!(err, tb_core::DbError::Disconnected) {
                            tab.structure_error = None;
                        } else {
                            tab.structure_error = Some(err.to_string());
                        }
                    }
                }
            }

            WorkerEvent::QueryTick {
                session_id,
                tab_id,
                req_id,
                elapsed_ms,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                if let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut)
                    && tab.active_req_id == Some(req_id)
                    && tab.running
                {
                    tab.elapsed_ms = elapsed_ms;
                }
            }

            WorkerEvent::SessionModeUpdated {
                session_id,
                connect_req_id,
                mode_seq,
                mysql_quote_mode,
                mysql_grid_quote_mode,
                postgres_session_mode,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                if connect_req_id == session.active_connect_req_id
                    && let ConnectionState::Connected(ref mut data) = session.status
                    && mode_seq > data.mode_seq
                {
                    data.mode_seq = mode_seq;
                    if session.profile.engine == DbEngine::Mysql {
                        data.mysql_quote_mode = mysql_quote_mode;
                        data.mysql_grid_quote_mode = mysql_grid_quote_mode;
                    } else if session.profile.engine == DbEngine::Postgres {
                        data.postgres_session_mode = postgres_session_mode;
                    }
                }
            }

            WorkerEvent::QueryCompleted {
                session_id,
                tab_id,
                req_id,
                result,
                logs,
                recorded_history,
            } => {
                let origin_conn_id = {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    append_logs(&mut session.console_entries, logs);
                    if let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut)
                        && tab.active_req_id == Some(req_id)
                    {
                        tab.finish_query(result);
                    }
                    session.profile.id
                };
                if let Some(entry) = recorded_history {
                    for session in self.sessions.values_mut().filter(|s| s.profile.id == origin_conn_id) {
                        session.query_history.insert(0, entry.clone());
                        session.query_history.truncate(QUERY_HISTORY_LIMIT);
                    }
                }
            }

            WorkerEvent::QueryLibraryLoaded {
                session_id,
                saved_queries,
                saved_queries_loaded,
                history,
                history_loaded,
                error,
            } => {
                let mut tab_changed = false;
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    if saved_queries_loaded {
                        session.saved_queries = saved_queries;
                        for tab in session.tabs.iter_mut().filter_map(WorkspaceTab::as_query_mut) {
                            let Some(qid) = tab.saved_query_id else {
                                continue;
                            };
                            let found = session.saved_queries.iter().find(|s| s.id == qid).cloned();
                            if Self::reconcile_tab_with_saved_query(tab, found.as_ref()) {
                                tab_changed = true;
                            }
                        }
                    }
                    if history_loaded {
                        session.query_history = history;
                    }
                }
                if tab_changed {
                    self.flush_session_workspace_state(session_id);
                    if self.screen == Screen::Workspace(session_id) {
                        self.sync_window_title(tx);
                    }
                }
                if let Some(err) = error {
                    self.set_notice(err, true);
                }
            }

            WorkerEvent::SavedQueryMutated {
                session_id,
                tab_id,
                saved,
                saved_queries,
                saved_queries_loaded,
                error,
            } => {
                let matching_dialog = matches!(&self.overlay, OverlayState::SaveQuery(m)
                    if m.session_id == session_id && Some(m.tab_id) == tab_id);
                if let Some(tid) = tab_id
                    && let Some(tab) = self.sessions.get_mut(&session_id)
                        .and_then(|session| session.tab_mut(tid)).and_then(WorkspaceTab::as_query_mut)
                {
                    tab.saving = false;
                }
                if let Some(err) = error {
                    if matching_dialog && let OverlayState::SaveQuery(m) = &mut self.overlay {
                        m.error = Some(err);
                    } else {
                        self.set_notice(err, true);
                    }
                    return;
                }
                let mut origin_conn_id = None;
                let mut saved_notice = None;
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    origin_conn_id = Some(session.profile.id);
                    if saved_queries_loaded {
                        session.saved_queries = saved_queries.clone();
                    } else if let Some(saved_q) = &saved {
                        Self::upsert_saved_query_entry(&mut session.saved_queries, saved_q);
                    }
                    if let (Some(saved_q), Some(tid)) = (&saved, tab_id)
                        && let Some(tab) = session.tab_mut(tid).and_then(WorkspaceTab::as_query_mut)
                    {
                        tab.saved_query_id = Some(saved_q.id);
                        tab.title = saved_q.name.clone();
                        tab.saved_snapshot = saved_q.sql.clone();
                        saved_notice = Some(if tab.is_dirty() {
                            format!("Saved an earlier version of \"{}\"", tab.title)
                        } else {
                            format!("Saved query \"{}\"", tab.title)
                        });
                    }
                }
                if let Some(conn_id) = origin_conn_id {
                    let global_queries: Vec<SavedQuery> = saved_queries
                        .iter()
                        .filter(|q| q.connection_id.is_none())
                        .cloned()
                        .collect();
                    for (&sid, other) in &mut self.sessions {
                        if sid == session_id {
                            continue;
                        }
                        if saved_queries_loaded {
                            if other.profile.id == conn_id {
                                other.saved_queries = saved_queries.clone();
                            } else {
                                other.saved_queries.retain(|q| q.connection_id.is_some());
                                other.saved_queries.extend(global_queries.iter().cloned());
                                other
                                    .saved_queries
                                    .sort_by_key(|a| std::cmp::Reverse(a.updated_at));
                            }
                        } else if let Some(saved_q) = &saved {
                            if saved_q.connection_id.is_none() || saved_q.connection_id == Some(other.profile.id) {
                                Self::upsert_saved_query_entry(&mut other.saved_queries, saved_q);
                            } else {
                                other.saved_queries.retain(|q| q.id != saved_q.id);
                            }
                        }
                    }
                }
                let mut changed_sessions = Vec::new();
                if let Some(saved_q) = &saved {
                    for (&sid, sess) in &mut self.sessions {
                        let applicable =
                            saved_q.connection_id.is_none() || saved_q.connection_id == Some(sess.profile.id);
                        let mut changed = false;
                        for tab in sess.tabs.iter_mut().filter_map(WorkspaceTab::as_query_mut) {
                            if (sid == session_id && Some(tab.tab_id) == tab_id)
                                || tab.saved_query_id != Some(saved_q.id)
                            {
                                continue;
                            }
                            if Self::reconcile_tab_with_saved_query(tab, applicable.then_some(saved_q)) {
                                changed = true;
                            }
                        }
                        if changed {
                            changed_sessions.push(sid);
                        }
                    }
                }
                if saved_notice.is_some() {
                    self.flush_session_workspace_state(session_id);
                }
                for &sid in &changed_sessions {
                    if saved_notice.is_none() || sid != session_id {
                        self.flush_session_workspace_state(sid);
                    }
                }
                let active_changed = matches!(
                    self.screen,
                    Screen::Workspace(active) if changed_sessions.contains(&active)
                );
                if saved_notice.is_some() || active_changed {
                    self.sync_window_title(tx);
                }
                if let Some(message) = saved_notice {
                    self.set_notice(message, false);
                    if matching_dialog && let OverlayState::SaveQuery(m) = std::mem::take(&mut self.overlay)
                        && let Some(request) = m.close
                    {
                        self.resume_close(request, tx);
                    }
                }
            }

            WorkerEvent::LibraryDeleted { target, result } => self.finish_library_deletion(target, result),

            WorkerEvent::OperationFailed {
                session_id,
                req_id,
                error,
            } => {
                let mark_failed = {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    let is_pending_switch = session.pending_db_switch_req == Some(req_id);
                    if !is_pending_switch && session.latest_req_id != req_id {
                        return;
                    }
                    if is_pending_switch {
                        session.pending_db_switch_req = None;
                    }
                    if matches!(session.status, ConnectionState::Connecting) {
                        session.set_status(ConnectionState::Failed(error.to_string()));
                        true
                    } else {
                        false
                    }
                };
                if !matches!(error, tb_core::DbError::Disconnected) {
                    self.set_notice(error.to_string(), true);
                }
                if (mark_failed || !matches!(error, tb_core::DbError::Disconnected))
                    && self.screen == Screen::Workspace(session_id)
                {
                    self.sync_window_title(tx);
                }
            }

            WorkerEvent::TestResult { req_id, result } => {
                if self.active_test_req_id != Some(req_id) {
                    return;
                }
                if let OverlayState::ConnectionForm(ref mut form) = self.overlay
                    && form.test_status == TestStatus::Testing(req_id)
                {
                    form.test_status = match result {
                        Ok(info) => TestStatus::Ok(format!("Connected: {}", info.version)),
                        Err(err) => TestStatus::Err(err.to_string()),
                    };
                }
            }

            WorkerEvent::CredentialLoaded {
                req_id,
                connection_id,
                result,
            } => {
                if self.active_cred_req_id != Some(req_id) {
                    return;
                }
                if let OverlayState::ConnectionForm(ref mut form) = self.overlay
                    && form.editing_id == Some(connection_id)
                {
                    form.loading_credential = false;
                    match result {
                        Ok(Some(pw)) => {
                            if !form.password_touched {
                                form.password = TextEdit::new(&pw);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            if !form.password_touched {
                                form.validation_error = Some(format!(
                                    "Failed to read stored password from keychain: {err}"
                                ));
                            }
                        }
                    }
                }
            }

            WorkerEvent::CredentialSaved { req_id, result, .. }
            | WorkerEvent::CredentialDeleted { req_id, result, .. } => {
                self.handle_credential_mutation_event(req_id, result, tx);
            }

            WorkerEvent::StagedChangesCommitted {
                session_id,
                tab_id,
                req_id,
                result,
                logs,
            } => {
                enum ReloadAfterCommit {
                    Table {
                        tab_id: TabId,
                        connect_req_id: RequestId,
                        request: PageRequest,
                    },
                    QueryResult {
                        tab_id: TabId,
                        result_idx: usize,
                        connect_req_id: RequestId,
                        sql: String,
                        row_limit: Option<usize>,
                        sql_mode: SqlSessionMode,
                    },
                }
                let mut reload_target: Option<ReloadAfterCommit> = None;
                let mut notice: Option<(String, bool)> = None;

                {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    let engine = session.profile.engine;
                    let sql_mode = session.sql_mode();
                    let connect_req_id = session.active_connect_req_id;
                    append_logs(&mut session.console_entries, logs);

                    if let Some(wtab) = session.tab_mut(tab_id) {
                        match &mut wtab.content {
                            TabContent::Table(tab) if tab.commit_req_id == Some(req_id) => {
                                let commit_gen = tab.commit_staged_gen.take();
                                tab.committing = false;
                                tab.commit_req_id = None;
                                match result {
                                    Ok(outcome) => {
                                        let changes = tab.staged.change_count();
                                        if commit_gen == Some(tab.staged_gen) {
                                            tab.clear_staged();
                                            tab.diff_drawer_open = false;
                                        }
                                        tab.commit_error = None;
                                        tab.editing_cell = None;
                                        tab.rebuild_diff_state();
                                        reload_target = Some(ReloadAfterCommit::Table {
                                            tab_id,
                                            connect_req_id,
                                            request: tab.requested_page.take().unwrap_or_else(|| tab.page_request()),
                                        });
                                        notice = Some((
                                            format!(
                                                "Committed {changes} change(s) ({} rows affected · {} ms)",
                                                outcome.total_rows_affected, outcome.elapsed_ms
                                            ),
                                            false,
                                        ));
                                    }
                                    Err(err) => {
                                        if let DbError::NonTransactionalTable { ref support, .. } = err {
                                            if let Some(page) = &mut tab.page {
                                                page.transaction_support = support.clone();
                                            }
                                            if let Some(st) = &mut tab.structure {
                                                st.stats.transaction_support = support.clone();
                                            }
                                            tab.editing_cell = None;
                                        }
                                        let msg = err.to_string();
                                        tab.commit_error = Some(msg.clone());
                                        tab.diff_drawer_open = true;
                                        notice = Some((msg, true));
                                    }
                                }
                            }
                            TabContent::Query(q) => {
                                let row_limit = q.row_limit;
                                if let Some((result_idx, res)) = q
                                    .results
                                    .iter_mut()
                                    .enumerate()
                                    .find(|(_, r)| r.commit_req_id == Some(req_id))
                                {
                                    let commit_gen = res.commit_staged_gen.take();
                                    res.committing = false;
                                    res.commit_req_id = None;
                                    match result {
                                        Ok(outcome) => {
                                            let changes = res.staged.change_count();
                                            if commit_gen == Some(res.staged_gen) {
                                                res.clear_staged();
                                                res.diff_drawer_open = false;
                                            }
                                            res.commit_error = None;
                                            res.editing_cell = None;
                                            res.rebuild_diff_state(engine);
                                            reload_target = Some(ReloadAfterCommit::QueryResult {
                                                tab_id,
                                                result_idx,
                                                connect_req_id,
                                                sql: res.statement.sql.clone(),
                                                row_limit,
                                                sql_mode,
                                            });
                                            notice = Some((
                                                format!(
                                                    "Committed {changes} change(s) ({} rows affected · {} ms)",
                                                    outcome.total_rows_affected, outcome.elapsed_ms
                                                ),
                                                false,
                                            ));
                                        }
                                        Err(err) => {
                                            if let DbError::NonTransactionalTable { ref support, .. } = err {
                                                if let Some(ref mut target) = res.statement.edit_target {
                                                    target.transaction_support = support.clone();
                                                }
                                                res.editing_cell = None;
                                            }
                                            let msg = err.to_string();
                                            res.commit_error = Some(msg.clone());
                                            res.diff_drawer_open = true;
                                            notice = Some((msg, true));
                                        }
                                    }
                                }
                            }
                            TabContent::Table(_) => {}
                        }
                    }
                }

                if let Some((msg, is_err)) = notice {
                    self.set_notice(msg, is_err);
                }
                match reload_target {
                    Some(ReloadAfterCommit::Table {
                        tab_id: tid,
                        connect_req_id,
                        request,
                    }) => {
                        let next_req = self.alloc_req_id();
                        if let Some(t) = self
                            .sessions
                            .get_mut(&session_id)
                            .and_then(|s| s.tab_mut(tid))
                            .and_then(WorkspaceTab::as_table_mut)
                        {
                            t.start_page(Some(next_req), &request);
                        }
                        if let Some(worker) = &self.worker {
                            worker.send(WorkerCmd::FetchTablePage {
                                session_id,
                                tab_id: tid,
                                req_id: next_req,
                                connect_req_id,
                                request,
                            });
                        }
                    }
                    Some(ReloadAfterCommit::QueryResult {
                        tab_id: tid,
                        result_idx,
                        connect_req_id,
                        sql,
                        row_limit,
                        sql_mode,
                    }) => {
                        let next_req = self.alloc_req_id();
                        if let Some(res) = self
                            .sessions
                            .get_mut(&session_id)
                            .and_then(|s| s.tab_mut(tid))
                            .and_then(WorkspaceTab::as_query_mut)
                            .and_then(|q| q.results.get_mut(result_idx))
                        {
                            res.refreshing = true;
                            res.pending_statement = None;
                            res.refresh_req_id = Some(next_req);
                        }
                        if let Some(worker) = &self.worker {
                            worker.send(WorkerCmd::RefreshQueryResult {
                                session_id,
                                tab_id: tid,
                                result_idx,
                                req_id: next_req,
                                connect_req_id,
                                sql,
                                row_limit,
                                expected_sql_mode: sql_mode,
                            });
                        }
                    }
                    None => {}
                }
            }

            WorkerEvent::QueryResultRefreshed {
                session_id,
                tab_id,
                result_idx,
                req_id,
                result,
                logs,
            } => {
                let mut err_notice: Option<String> = None;
                {
                    let Some(session) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    let engine = session.profile.engine;
                    append_logs(&mut session.console_entries, logs);
                    if let Some(res) = session
                        .tab_mut(tab_id)
                        .and_then(WorkspaceTab::as_query_mut)
                        .and_then(|q| q.results.get_mut(result_idx))
                        && res.refresh_req_id == Some(req_id)
                    {
                        res.refreshing = false;
                        res.refresh_req_id = None;
                        match result {
                            Ok(stmt_res) => {
                                if let Some(stmt_err) = stmt_res.error {
                                    err_notice = Some(format!("Refreshing query result failed: {stmt_err}"));
                                } else if res.committing || res.staged.has_changes() {
                                    res.pending_statement = Some(stmt_res);
                                } else {
                                    res.apply_refreshed_statement(engine, stmt_res, true);
                                }
                            }
                            Err(err) => {
                                if !matches!(err, DbError::Disconnected) {
                                    err_notice = Some(format!("Refreshing query result failed: {err}"));
                                }
                            }
                        }
                    }
                }
                if let Some(msg) = err_notice {
                    self.set_notice(msg, true);
                }
            }

            WorkerEvent::ExplainCompleted {
                session_id,
                tab_id,
                req_id,
                result,
                logs,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                append_logs(&mut session.console_entries, logs);
                if let Some(tab) = session.tab_mut(tab_id).and_then(WorkspaceTab::as_query_mut)
                    && tab.explain_req_id == Some(req_id)
                {
                    tab.explain_loading = false;
                    tab.explain_req_id = None;
                    tab.show_explain = true;
                    match result {
                        Ok(plan) => {
                            tab.explain_plan = Some(*plan);
                            tab.explain_error = None;
                        }
                        Err(err) => {
                            if !matches!(err, tb_core::DbError::Disconnected) {
                                tab.explain_error = Some(err.to_string());
                            }
                        }
                    }
                }
            }

            WorkerEvent::FkPeekLoaded {
                session_id,
                tab_id,
                req_id,
                result,
                logs,
            } => {
                let Some(session) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                append_logs(&mut session.console_entries, logs);
                if let Some(wtab) = session.tab_mut(tab_id) {
                    let peek_slot = match &mut wtab.content {
                        TabContent::Table(tab) => Some(&mut tab.fk_peek),
                        TabContent::Query(q) => q
                            .results
                            .iter_mut()
                            .find(|r| r.fk_peek.as_ref().is_some_and(|p| p.req_id == Some(req_id)))
                            .map(|r| &mut r.fk_peek),
                    };
                    if let Some(slot) = peek_slot
                        && let Some(ref mut peek) = *slot
                        && peek.req_id == Some(req_id)
                    {
                        peek.loading = false;
                        match result {
                            Ok(row) => {
                                peek.result = Some(row);
                                peek.error = None;
                            }
                            Err(err) => {
                                if matches!(err, tb_core::DbError::Disconnected) {
                                    *slot = None;
                                } else {
                                    peek.error = Some(err.to_string());
                                }
                            }
                        }
                    }
                }
            }

            WorkerEvent::SettingsSaved { req_id, result } => {
                self.handle_settings_saved(req_id, result);
            }

            WorkerEvent::WorkspaceStateSaved {
                req_id,
                connection_id,
                connection_name,
                session_id,
                result,
            } => {
                self.handle_workspace_state_saved(req_id, connection_id, connection_name, session_id, result);
            }

            WorkerEvent::ExportCompleted {
                req_id,
                path,
                row_count,
                result,
            } => {
                self.apply_export_result(Some(req_id), path, row_count, result);
            }
        }
    }

    fn handle_settings_saved(&mut self, req_id: RequestId, result: Result<(), String>) {
        if self.latest_settings_save_req != Some(req_id) {
            return;
        }
        self.latest_settings_save_req = None;
        self.apply_settings_save_result(result);
    }

    fn handle_workspace_state_saved(
        &mut self,
        req_id: RequestId,
        connection_id: ConnectionId,
        connection_name: String,
        session_id: SessionId,
        result: Result<(), String>,
    ) {
        if self.latest_workspace_save_req.get(&connection_id) != Some(&req_id) {
            return;
        }
        self.latest_workspace_save_req.remove(&connection_id);
        match result {
            Ok(()) => {
                self.workspace_persist_failed.remove(&connection_id);
            }
            Err(err) => {
                self.workspace_persist_failed.insert(connection_id);
                for (sid, session) in &mut self.sessions {
                    if *sid == session_id || session.profile.id == connection_id {
                        session.workspace_dirty = true;
                    }
                }
                self.set_notice(
                    format!("Failed to autosave queries for \"{connection_name}\": {err}"),
                    true,
                );
            }
        }
    }

    pub fn has_pending_settings_save(&self) -> bool {
        self.latest_settings_save_req.is_some()
    }

    pub fn load_settings_from(&mut self, path: PathBuf) {
        self.settings_path = path.clone();
        self.apply_settings_load(SettingsStore::at(path).load());
    }

    fn apply_settings_load(&mut self, result: Result<AppSettings, StorageError>) {
        self.latest_settings_save_req = None;
        match result {
            Ok(settings) => {
                self.appearance = appearance_from_pref(settings.appearance);
                self.record_query_history = settings.record_query_history;
                if let Some(width) = settings.session_rail_width {
                    self.session_rail_width =
                        f32::from(width).clamp(SESSION_RAIL_MIN_WIDTH, SESSION_RAIL_MAX_WIDTH);
                }
                self.settings_save_error = None;
                self.settings_load_failed = false;
            }
            Err(err) => {
                let defaults = AppSettings {
                    record_query_history: false,
                    ..AppSettings::default()
                };
                self.appearance = appearance_from_pref(defaults.appearance);
                self.record_query_history = defaults.record_query_history;
                self.settings_load_failed = true;
                self.settings_backup_epoch = self.settings_backup_epoch.wrapping_add(1);
                self.settings_save_error = Some(format!(
                    "Failed to load settings from disk ({err}). Query history recording has been paused until settings are saved or fixed."
                ));
                self.set_notice(
                    format!("Failed to load settings: {err}. Query history recording paused."),
                    true,
                );
            }
        }
    }

    pub fn persist_layout_settings(&mut self) {
        if self.settings_save_error.is_some() || self.settings_load_failed {
            return;
        }
        self.persist_settings();
    }

    fn current_app_settings(&self) -> AppSettings {
        AppSettings {
            appearance: pref_from_appearance(self.appearance),
            record_query_history: self.record_query_history,
            session_rail_width: Some(
                self.session_rail_width
                    .round()
                    .clamp(SESSION_RAIL_MIN_WIDTH, SESSION_RAIL_MAX_WIDTH) as u16,
            ),
            ..AppSettings::default()
        }
    }

    fn apply_settings_save_result(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.settings_load_failed = false;
                let had_error = self.settings_save_error.take().is_some();
                if had_error
                    && self.status_notice.as_ref().is_some_and(|n| {
                        n.is_error
                            && (n.message.starts_with("Failed to save settings:")
                                || n.message.starts_with("Failed to load settings:"))
                    })
                {
                    self.status_notice = None;
                }
            }
            Err(err) => {
                self.settings_save_error = Some(format!(
                    "Failed to save settings to disk ({err}). Changes apply to this session only and will reset on restart."
                ));
                self.set_notice(format!("Failed to save settings: {err}"), true);
            }
        }
    }

    fn persist_settings_sync(&mut self) {
        if !self.persist_enabled {
            return;
        }
        let store = SettingsStore::at(self.settings_path.clone());
        let settings = self.current_app_settings();
        let result = if self.settings_load_failed {
            store.backup_and_save(&settings).map(|_| ())
        } else {
            store.save(&settings)
        };
        self.apply_settings_save_result(result.map_err(|err| err.to_string()));
    }

    pub fn persist_settings(&mut self) {
        if !self.persist_enabled {
            return;
        }
        if self.worker.is_some() {
            let req_id = self.alloc_req_id();
            let path = self.settings_path.clone();
            let settings = self.current_app_settings();
            let backup_epoch = self.settings_load_failed.then_some(self.settings_backup_epoch);
            let sent = self.worker.as_ref().is_some_and(|worker| {
                worker.try_send(WorkerCmd::SaveSettings {
                    req_id,
                    path,
                    settings,
                    backup_epoch,
                })
            });
            if sent {
                self.latest_settings_save_req = Some(req_id);
                return;
            }
        }
        self.persist_settings_sync();
    }

    pub fn set_appearance(&mut self, scheme: ColorScheme, tx: &mut Tx) {
        self.appearance = scheme;
        tx.set_color_scheme(scheme);
        self.persist_settings();
    }

    pub fn set_record_query_history(&mut self, enabled: bool) {
        self.record_query_history = enabled;
        self.persist_settings();
    }

    pub fn toggle_active_query_tab_history(&mut self) {
        let global_enabled = self.record_query_history;
        if let Some(tab) = self.active_session_mut().and_then(SessionState::active_query_tab_mut) {
            let next = !tab.effective_record_history(global_enabled);
            tab.record_history_override = Some(next);
        }
    }

    pub fn open_settings(&mut self) {
        self.launcher_context_menu = None;
        self.sort_dropdown_open = false;
        self.menu_bar.close();
        if let Some(session) = self.active_session_mut() {
            session.schema_dropdown_open = false;
        }
        self.overlay = OverlayState::Settings;
    }

    pub fn open_about(&mut self) {
        self.launcher_context_menu = None;
        self.sort_dropdown_open = false;
        self.menu_bar.close();
        if let Some(session) = self.active_session_mut() {
            session.schema_dropdown_open = false;
        }
        self.overlay = OverlayState::About;
    }

    pub fn set_automatic_update_checks(&mut self, enabled: bool) {
        self.update.snapshot.automatic = enabled;
        if let Some(ref bridge) = self.update_bridge {
            bridge.set_automatic_checks(enabled);
        }
    }

    pub fn set_notice(&mut self, message: impl Into<String>, is_error: bool) {
        self.set_notice_inner(message.into(), is_error, None);
    }

    pub fn set_notice_with_reveal(&mut self, message: impl Into<String>, path: PathBuf) {
        self.set_notice_inner(message.into(), false, Some(path));
    }

    fn set_notice_inner(&mut self, message: String, is_error: bool, reveal_path: Option<PathBuf>) {
        let was_hovered = self.status_notice.as_ref().is_some_and(|n| n.hovered);
        let duration = if is_error {
            STATUS_NOTICE_ERROR_DURATION_SECS
        } else {
            STATUS_NOTICE_DURATION_SECS
        };
        let timer = if was_hovered {
            StatusNoticeTimer::Paused { remaining: duration }
        } else {
            StatusNoticeTimer::Pending { duration }
        };
        self.status_notice = Some(StatusNotice {
            message,
            is_error,
            hovered: was_hovered,
            timer,
            reveal_path,
        });
    }

    fn handle_credential_mutation_event(
        &mut self,
        req_id: RequestId,
        result: Result<(), String>,
        tx: &mut Tx,
    ) {
        if self
            .pending_profile_save
            .as_ref()
            .is_some_and(|p| p.req_id == req_id)
        {
            let Some(pending) = self.pending_profile_save.take() else {
                return;
            };
            let form_matches = matches!(
                self.overlay,
                OverlayState::ConnectionForm(ref form) if form.saving_req_id == Some(req_id)
            );
            if let OverlayState::ConnectionForm(ref mut form) = self.overlay
                && form.saving_req_id == Some(req_id)
            {
                form.saving_req_id = None;
            }
            match result {
                Ok(()) => {
                    self.pending_credential_deletes.remove(&pending.profile.id);
                    if pending.cancelled {
                        let name = pending.profile.name.clone();
                        let (merged_recent, any_out_of_sync) = self.apply_saved_profile_to_state(
                            &pending.profile,
                            pending.next_store,
                            pending.password_mutated,
                        );
                        if any_out_of_sync {
                            self.set_notice(
                                format!(
                                    "Saved connection \"{name}\". Reconnect the active session to apply updated settings."
                                ),
                                false,
                            );
                        } else {
                            self.set_notice(format!("Saved connection \"{name}\""), false);
                        }
                        self.persist_merged_recent_if_needed(merged_recent);
                    } else {
                        self.finish_profile_save(pending, None, tx);
                    }
                }
                Err(cred_err) => {
                    let mut rollback = self.current_store_data();
                    rollback.folders = pending.previous_folders.clone();
                    match self.save_store_data(&rollback) {
                        Ok(()) => {
                            let msg = format!(
                                "Failed to update keychain ({cred_err}). Profile changes were reverted."
                            );
                            if form_matches
                                && let OverlayState::ConnectionForm(ref mut form) = self.overlay
                            {
                                form.validation_error = Some(msg.clone());
                            }
                            self.set_notice(msg, true);
                        }
                        Err(rb_err) => {
                            if pending.deleting_credential {
                                self.pending_credential_deletes.insert(pending.profile.id);
                            }
                            let _ = self.apply_saved_profile_to_state(
                                &pending.profile,
                                pending.next_store,
                                pending.password_mutated,
                            );
                            if form_matches
                                && let OverlayState::ConnectionForm(ref mut form) = self.overlay
                            {
                                form.editing_id = Some(pending.profile.id);
                                form.validation_error = Some(format!(
                                    "Failed to update keychain ({cred_err}) and failed to revert connections file ({rb_err}). Retry Save or switch password mode."
                                ));
                            }
                            self.set_notice(
                                format!(
                                    "Failed to update keychain ({cred_err}) and failed to revert connections file ({rb_err})"
                                ),
                                true,
                            );
                        }
                    }
                }
            }
            return;
        }

        if self
            .pending_profile_delete
            .as_ref()
            .is_some_and(|p| p.req_id == req_id)
        {
            let Some(pending) = self.pending_profile_delete.take() else {
                return;
            };
            match result {
                Ok(()) => {
                    self.pending_credential_deletes
                        .remove(&pending.connection_id);
                    self.finish_profile_delete(
                        pending.connection_id,
                        &pending.connection_name,
                        pending.next_store,
                        true,
                    );
                }
                Err(cred_err) => {
                    let mut rollback = self.current_store_data();
                    rollback.folders = pending.previous_folders;
                    match self.save_store_data(&rollback) {
                        Ok(()) => {
                            let msg = format!(
                                "Failed to remove password from keychain ({cred_err}). Connection \"{}\" was not deleted.",
                                pending.connection_name
                            );
                            self.delete_confirm_error = Some(msg.clone());
                            self.set_notice(msg, true);
                        }
                        Err(rb_err) => {
                            self.finish_profile_delete(
                                pending.connection_id,
                                &pending.connection_name,
                                pending.next_store,
                                false,
                            );
                            self.set_notice(
                                format!(
                                    "Deleted \"{}\", but failed to remove its keychain password ({cred_err}) and failed to restore connections file ({rb_err}).",
                                    pending.connection_name
                                ),
                                true,
                            );
                        }
                    }
                }
            }
        }
    }

    pub fn dismiss_status_notice(&mut self) {
        self.status_notice = None;
    }

    pub fn pin_status_notice(&mut self, tx: &mut Tx) {
        if let Some(ref mut notice) = self.status_notice {
            notice.timer = StatusNoticeTimer::Pinned;
        }
        tx.live_only();
    }

    pub fn hover_status_notice(&mut self, hovered: bool, tx: &mut Tx) {
        if let Some(ref mut notice) = self.status_notice {
            notice.hovered = hovered;
            let now = tx.clock();
            if hovered {
                notice.timer = match notice.timer {
                    StatusNoticeTimer::Pending { duration } => StatusNoticeTimer::Paused { remaining: duration },
                    StatusNoticeTimer::Running { due } => StatusNoticeTimer::Paused {
                        remaining: (due - now).max(0.0),
                    },
                    StatusNoticeTimer::Paused { remaining } => StatusNoticeTimer::Paused { remaining },
                    StatusNoticeTimer::Pinned => StatusNoticeTimer::Pinned,
                };
            } else if let StatusNoticeTimer::Paused { remaining } = notice.timer {
                let left = remaining.max(STATUS_NOTICE_LEAVE_GRACE_SECS);
                notice.timer = StatusNoticeTimer::Running { due: now + left };
                tx.wake_after(Duration::from_secs_f64(left));
            }
        }
        tx.live_only();
    }

    pub fn tick_status_notice(&mut self, now: f64, tx: &mut Tx) -> bool {
        let Some(ref mut notice) = self.status_notice else {
            return false;
        };
        match notice.timer {
            StatusNoticeTimer::Pending { duration } => {
                notice.timer = StatusNoticeTimer::Running { due: now + duration };
                tx.wake_after(Duration::from_secs_f64(duration));
                false
            }
            StatusNoticeTimer::Running { due } => {
                if now + 1e-3 >= due {
                    self.status_notice = None;
                    true
                } else {
                    tx.wake_after(Duration::from_secs_f64((due - now).max(0.0)));
                    false
                }
            }
            StatusNoticeTimer::Paused { .. } | StatusNoticeTimer::Pinned => false,
        }
    }

    fn tick_pending_menu_key(&mut self, now: f64, tx: &mut Tx) -> bool {
        let Some(pending) = self.menu_bar.pending_key.as_mut() else {
            return false;
        };
        // Wait for the clock to advance past the frame that closed the menu and restored focus;
        // Rune's same-clock `AppSpec::poll` follow-up rounds run before view commit.
        match pending.queued_at {
            None => {
                pending.queued_at = Some(now);
                tx.wake_after(Duration::ZERO);
                return false;
            }
            Some(queued_at) if now <= queued_at => {
                tx.wake_after(Duration::ZERO);
                return false;
            }
            Some(_) => {}
        }
        if let Some(pending) = self.menu_bar.pending_key.take() {
            tx.send_key(pending.event);
            return true;
        }
        false
    }

    pub fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = self.apply_worker_events(tx);
        changed |= self.tick_pending_menu_key(now, tx);
        changed |= self.tick_workspace_autosave(now, tx);
        changed |= self.tick_status_notice(now, tx);
        changed
    }

    pub fn check_for_updates(&mut self) {
        if let Some(ref bridge) = self.update_bridge {
            self.update.manual_check_pending = true;
            bridge.check_now();
            self.set_notice("Checking for updates…", false);
        } else {
            let notice = manual_check_notice(&self.update.snapshot.status).unwrap_or_else(|| {
                (
                    format!(
                        "TableBricks {} is running outside a packaged macOS app bundle; auto-updates are disabled.",
                        self.update.running_version
                    ),
                    false,
                )
            });
            self.set_notice(notice.0, notice.1);
        }
    }

    pub fn restart_to_update(&mut self, tx: &mut Tx) {
        self.resume_close(CloseRequest::new(CloseTarget::Restart), tx);
    }

    pub fn open_update_download(&mut self, tx: &mut Tx) {
        if let Some(ref bridge) = self.update_bridge {
            bridge.open_download();
        } else if let UpdateStatus::Available { download_url, .. } = &self.update.snapshot.status {
            let url = download_url.clone();
            if tx.open_url(&url).is_err() {
                self.set_notice(format!("Could not open browser for {url}"), true);
            }
        }
    }

    pub fn open_update_notes(&mut self, tx: &mut Tx) {
        if let Some(ref bridge) = self.update_bridge {
            bridge.open_notes();
        } else if let UpdateStatus::Ready { notes_url: Some(url), .. }
        | UpdateStatus::Available { notes_url: Some(url), .. } = &self.update.snapshot.status
        {
            let url = url.clone();
            if tx.open_url(&url).is_err() {
                self.set_notice(format!("Could not open browser for {url}"), true);
            }
        }
    }

    pub fn toggle_update_notes(&mut self) {
        self.update.notes_expanded = !self.update.notes_expanded;
    }

    pub fn dismiss_update_os_warning(&mut self) {
        self.update.dismissed_os_warning = true;
    }

    pub fn install_update_on_quit(&mut self) {
        if let Some(ref bridge) = self.update_bridge {
            let _installed = bridge.install_on_quit();
        }
    }

    pub fn has_uncommitted_staged_edits(&self) -> bool {
        self.sessions
            .values()
            .any(SessionState::has_staged_edits_or_committing)
    }

    pub fn handle_close_request(&mut self, tx: &mut Tx) -> rune::CloseResponse {
        if self.can_close(&CloseRequest::new(CloseTarget::App), tx) {
            self.flush_all_workspace_states();
            rune::CloseResponse::Close
        } else {
            rune::CloseResponse::Defer
        }
    }

    pub fn handle_quit_request(&mut self, reason: QuitReason, tx: &mut Tx) -> QuitResponse {
        if self.can_close(&CloseRequest::new(CloseTarget::App), tx) {
            self.flush_all_workspace_states();
            return QuitResponse::Quit;
        }
        // The updater requests termination only after the bundle swap. Its relauncher can time out.
        if reason == QuitReason::Update
            && let UpdateStatus::Installing { version } = &self.update.snapshot.status
        {
            self.update.snapshot.status = UpdateStatus::Failed(UpdateFailure::Relaunch { version: version.clone() });
        }
        QuitResponse::Defer
    }

    pub fn sync_window_title(&self, tx: &mut Tx) {
        let title = match self.active_session() {
            None => "TableBricks".to_owned(),
            Some(session) => match &session.status {
                ConnectionState::Connected(data) => {
                    let active_tab = session.active_tab();
                    match (&data.active_database, active_tab, &data.selected_object) {
                        (Some(db), Some(tab), _) => match &tab.content {
                            TabContent::Table(t) => format!(
                                "{} — {} — {}.{}",
                                session.profile.name, db, t.schema, t.object_name
                            ),
                            TabContent::Query(q) => format!("{} — {} — {}", session.profile.name, db, q.title),
                        },
                        (Some(db), None, Some((schema, obj))) => {
                            format!("{} — {} — {}.{}", session.profile.name, db, schema, obj)
                        }
                        (Some(db), None, None) => format!("{} — {}", session.profile.name, db),
                        (None, Some(tab), _) => format!("{} — {}", session.profile.name, tab.title()),
                        (None, None, _) => format!("{} — TableBricks", session.profile.name),
                    }
                }
                ConnectionState::Connecting => format!("{} (Connecting…) — TableBricks", session.profile.name),
                ConnectionState::Reconnecting => format!("{} (Reconnecting…) — TableBricks", session.profile.name),
                ConnectionState::Disconnected { .. } | ConnectionState::Failed(_) => {
                    format!("{} (Disconnected) — TableBricks", session.profile.name)
                }
            },
        };
        tx.set_title(title);
    }
}

fn update_version_key(status: &UpdateStatus) -> Option<&str> {
    match status {
        UpdateStatus::Ready { version, .. }
        | UpdateStatus::Available { version, .. }
        | UpdateStatus::Downloading { version, .. }
        | UpdateStatus::Installing { version } => Some(version.as_str()),
        UpdateStatus::Failed(UpdateFailure::RequiresNewerOs { version, .. })
        | UpdateStatus::Failed(UpdateFailure::Relaunch { version })
        | UpdateStatus::Failed(UpdateFailure::RelaunchRecovery { version, .. }) => {
            Some(version.as_str())
        }
        _ => None,
    }
}

fn append_logs(entries: &mut Vec<ConsoleLogEntry>, logs: Vec<ExecutedSql>) {
    for log in logs {
        entries.push(ConsoleLogEntry::from_executed(log));
    }
    const MAX_LOGS: usize = 300;
    if entries.len() > MAX_LOGS {
        let excess = entries.len() - MAX_LOGS;
        entries.drain(0..excess);
    }
}

fn workspace_scope_key(engine: DbEngine, database: Option<&str>) -> Option<String> {
    match engine {
        DbEngine::Sqlite => Some(String::new()),
        DbEngine::Postgres | DbEngine::Mysql => database
            .map(str::trim)
            .filter(|db| !db.is_empty())
            .map(str::to_owned),
    }
}

fn next_query_seq_for_tabs(tabs: &[WorkspaceTab], min_seq: u64) -> u64 {
    let max_existing = tabs
        .iter()
        .filter_map(WorkspaceTab::as_query)
        .filter_map(|q| q.title.strip_prefix("Query ")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    min_seq.max(max_existing.saturating_add(1))
}

fn statements_for_all(
    text: &str,
    engine: DbEngine,
    sql_mode: SqlSessionMode,
) -> Option<(Vec<String>, String)> {
    let stmts = split_statements_for_engine_with_session_mode(text, engine, sql_mode);
    if stmts.is_empty() {
        return None;
    }
    let sql_text = trim_sql_whitespace_for_engine(engine, text).to_owned();
    Some((stmts.into_iter().map(|s| s.sql).collect(), sql_text))
}

fn statements_for_current(
    editor: &TextEdit,
    engine: DbEngine,
    sql_mode: SqlSessionMode,
) -> Option<(Vec<String>, String)> {
    if editor.anchor != editor.focus {
        return statements_for_all(editor.selected(), engine, sql_mode);
    }
    let stmt = statement_at_cursor_for_engine_with_session_mode(
        &editor.text,
        editor.anchor,
        editor.focus,
        engine,
        sql_mode,
    )?;
    let sql = stmt.sql;
    Some((vec![sql.clone()], sql))
}

fn concise_sql_title(sql: &str, fallback_seq: u64) -> String {
    let first_line = sql
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("--"))
        .unwrap_or("");
    if first_line.is_empty() {
        return format!("Query {fallback_seq}");
    }
    let mut out: String = first_line.chars().take(24).collect();
    if first_line.chars().count() > 24 {
        out.push('…');
    }
    out
}

fn connection_matches_search(c: &ConnectionProfile, query_lower: &str) -> bool {
    query_lower.is_empty()
        || c.name.to_ascii_lowercase().contains(query_lower)
        || c.engine.label().to_ascii_lowercase().contains(query_lower)
        || c.host.to_ascii_lowercase().contains(query_lower)
        || c.user.to_ascii_lowercase().contains(query_lower)
        || c.database
            .as_deref()
            .is_some_and(|d| d.to_ascii_lowercase().contains(query_lower))
        || c.file_path
            .as_ref()
            .is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().contains(query_lower))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_test_respects_disabled_and_cleared_passwords() {
        let mut form = ConnectionFormState::new_blank();
        assert_eq!(form.test_password_override(), None);
        form.password = TextEdit::new("greendale");
        assert_eq!(form.test_password_override().as_deref(), Some("greendale"));
        for mode in [PasswordMode::None, PasswordMode::AskEveryTime] {
            form.password_mode = mode;
            assert_eq!(form.test_password_override(), None);
        }
        form.password_mode = PasswordMode::Keychain;
        form.set_engine(DbEngine::Sqlite);
        assert_eq!(form.test_password_override(), None);
        form.set_engine(DbEngine::Postgres);
        form.password_touched = true;
        form.password = TextEdit::new("");
        assert_eq!(form.test_password_override().as_deref(), Some(""));
    }

    #[test]
    fn plan_detected_in_output_cannot_inherit_an_earlier_explain_context() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let Some((_, scene)) = crate::scenes::SCENES.iter().find(|(name, _)| *name == "workspace-sql-editor-dark")
            else { panic!("missing SQL scene") };
        scene(&mut s);
        let Some(session) = s.active_session_mut() else { panic!("session") };
        let context = session.explain_context();
        assert!(context.is_some());
        let Some(q) = session.active_query_tab_mut() else { panic!("query") };
        q.explain_context = context;
        let mut output = q.results[1].statement.clone();
        output.sql = "EXPLAIN (FORMAT JSON) SELECT * FROM students".into();
        output.columns[0].name = "QUERY PLAN".into();
        output.rows = vec![vec![CellValue::Text(r#"[{"Plan":{"Node Type":"Result"}}]"#.into())]];
        q.finish_query(Ok(QueryBatchResult { results: vec![output], cancelled: false, total_elapsed_ms: 1 }));
        assert!(q.show_explain && q.explain_plan.is_some());
        assert!(q.explain_context.is_none());
    }

    #[test]
    fn rerun_keeps_previous_rows_on_failure_or_cancellation_but_shows_partial_results() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let Some((_, scene)) = crate::scenes::SCENES.iter().find(|(name, _)| *name == "workspace-sql-editor-dark")
            else { panic!("missing SQL scene") };
        scene(&mut s);
        let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) else { panic!("query") };
        let previous = q.results[0].table_key.clone();
        let completed = q.results[1].statement.clone();
        let batch = |results, cancelled| Ok(QueryBatchResult { results, cancelled, total_elapsed_ms: 5 });
        q.running = true;
        q.finish_query(Err(tb_core::DbError::InvalidInput("Missing parameter".into())));
        assert!(q.batch_error.as_deref().is_some_and(|e| e.contains("Missing parameter")));
        assert_eq!(q.results[0].table_key, previous);
        assert!(!q.running);

        q.finish_query(Err(tb_core::DbError::Disconnected));
        assert!(q.batch_error.is_none());
        assert_eq!(q.results[0].table_key, previous);

        let mut cancelled = completed.clone();
        cancelled.error = Some("Query cancelled".into());
        for outcome in [Err(tb_core::DbError::Cancelled), batch(vec![], true), batch(vec![cancelled.clone()], true)] {
            q.finish_query(outcome);
            assert!(q.batch_cancelled && q.batch_error.is_some());
            assert_eq!(q.results[0].table_key, previous);
        }
        let first = &mut q.results[0];
        first.staged.toggle_delete_row(0, &first.statement.rows[0]);
        q.finish_query(batch(vec![completed.clone(), cancelled.clone()], true));
        assert!(!q.batch_cancelled && q.batch_error.as_deref().is_some_and(|e| e.contains("preserve edits")));
        assert!(q.results[0].staged.is_row_deleted(0));
        q.results[0].clear_staged();
        q.finish_query(batch(vec![completed.clone(), cancelled], true));
        assert!(q.batch_cancelled && q.batch_error.is_none());
        assert_eq!(q.results[0].statement.sql, completed.sql);
    }

    #[test]
    fn failed_history_clear_keeps_entries_and_reports_the_storage_error() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let Some((_, scene)) = crate::scenes::SCENES.iter().find(|(name, _)| *name == "workspace-connected-dark")
            else { panic!("missing workspace scene") };
        scene(&mut s);
        let mut tx = Tx::default();
        s.request_clear_history(&mut tx);
        let OverlayState::DeleteFromLibrary { target, .. } = s.overlay else { panic!("confirmation") };
        s.handle_worker_event(WorkerEvent::LibraryDeleted {
            target, result: Err("Database is locked".into()),
        }, &mut tx);
        assert!(matches!(s.overlay, OverlayState::None));
        assert!(s.active_session().is_some_and(|session| session.query_history.len() == 3));
        assert!(s.status_notice.is_some_and(|n| n.is_error && n.message.contains("Database is locked")));
    }

    #[test]
    fn failed_saved_query_delete_preserves_the_library_and_open_editor() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let Some((_, scene)) = crate::scenes::SCENES.iter().find(|(name, _)| *name == "workspace-sql-saved-queries")
            else { panic!("missing saved queries scene") };
        scene(&mut s);
        let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) else { panic!("query") };
        let Some(id) = q.saved_query_id else { panic!("saved query") };
        let snapshot = q.saved_snapshot.clone();
        q.editor.text = "SELECT * FROM study_groups".into();
        let mut tx = Tx::default();
        s.request_delete_saved_query(id, &mut tx);
        s.handle_worker_event(WorkerEvent::LibraryDeleted {
            target: LibraryDeletion::SavedQuery(id), result: Err("Disk full".into()),
        }, &mut tx);
        assert!(matches!(s.overlay, OverlayState::None));
        assert!(s.status_notice.is_some_and(|n| n.is_error && n.message.contains("Disk full")));
        let Some(session) = s.sessions.values().next() else { panic!("session") };
        assert!(session.saved_queries.iter().any(|saved| saved.id == id));
        let Some(q) = session.active_query_tab() else { panic!("query") };
        assert_eq!(q.saved_query_id, Some(id));
        assert_eq!(q.saved_snapshot, snapshot);
        assert_eq!(q.editor.text, "SELECT * FROM study_groups");
    }

    #[test]
    fn failed_save_keeps_the_draft_and_cancelling_a_retry_prevents_late_close() {
        fn draft(s: &mut AppState) -> &mut QueryTabState {
            let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) else {
                panic!("draft should remain open");
            };
            q
        }

        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let sid = s.alloc_session_id();
        s.sessions.insert(sid, SessionState::new(sid, s.connections[0].clone(), RequestId::new(1)));
        s.screen = Screen::Workspace(sid);
        let mut tx = Tx::default();
        s.open_new_query_tab(&mut tx);
        let sql = "SELECT * FROM study_groups";
        let q = draft(&mut s);
        q.editor.text = sql.into();
        let tid = q.tab_id;
        s.close_active_tab(&mut tx);
        draft(&mut s).saving = true;
        s.handle_worker_event(WorkerEvent::SavedQueryMutated {
            session_id: sid,
            tab_id: Some(tid),
            saved: None,
            saved_queries: vec![],
            saved_queries_loaded: false,
            error: Some("Disk full".into()),
        }, &mut tx);
        let OverlayState::SaveQuery(m) = &s.overlay else { panic!("expected retry dialog") };
        assert_eq!(m.error.as_deref(), Some("Disk full"));
        let q = draft(&mut s);
        assert!(q.is_dirty() && !q.saving);
        assert_eq!(q.editor.text, sql);
        q.saving = true;
        s.cancel_save_query(&mut tx);
        let saved = SavedQuery {
            id: SavedQueryId::default(), connection_id: None, name: "Study groups".into(), folder: None,
            sql: sql.into(), updated_at: chrono::Utc::now(),
        };
        s.handle_worker_event(WorkerEvent::SavedQueryMutated {
            session_id: sid,
            tab_id: Some(tid),
            saved_queries: vec![saved.clone()],
            saved_queries_loaded: true,
            saved: Some(saved),
            error: None,
        }, &mut tx);
        let q = draft(&mut s);
        assert!(!q.is_dirty() && !q.saving);
    }

    #[test]
    fn session_mode_updated_ignores_stale_sequence_and_query_completed_preserves_mode() {
        let profile = ConnectionProfile::new_postgres("greendale_pg", "127.0.0.1", "troy");
        let conn_id = profile.id;
        let mut state = AppState::init_in_memory(StoreData {
            connections: vec![profile.clone()],
            ..StoreData::default()
        });
        let sid = SessionId::new(1);
        let connect_req_id = RequestId::new(1);
        let mut sess = SessionState::new(sid, profile, connect_req_id);
        sess.status = ConnectionState::Connected(Box::new(ConnectedData {
            server_version: "PostgreSQL 18.6".to_owned(),
            mode_seq: 0,
            mysql_quote_mode: None,
            mysql_grid_quote_mode: None,
            postgres_session_mode: Some(PostgresSessionMode::new(true)),
            databases: Vec::new(),
            active_database: Some("greendale".to_owned()),
            schemas: Vec::new(),
            active_schema: Some("public".to_owned()),
            objects: Vec::new(),
            expanded_columns: HashMap::new(),
            selected_object: None,
        }));
        let tid_a = state.alloc_tab_id();
        let tid_b = state.alloc_tab_id();
        sess.tabs.push(WorkspaceTab::new_query(tid_a, "Tab A".to_owned(), String::new(), None));
        sess.tabs.push(WorkspaceTab::new_query(tid_b, "Tab B".to_owned(), String::new(), None));
        state.sessions.insert(sid, sess);
        state.screen = Screen::Workspace(sid);

        let newer_mode = PostgresSessionMode::new(false);
        let older_mode = PostgresSessionMode::new(true);
        let mut tx = rune::Tx::default();

        state.handle_worker_event(
            WorkerEvent::SessionModeUpdated {
                session_id: sid,
                connect_req_id,
                mode_seq: 2,
                mysql_quote_mode: None,
                mysql_grid_quote_mode: None,
                postgres_session_mode: Some(newer_mode.clone()),
            },
            &mut tx,
        );
        state.handle_worker_event(
            WorkerEvent::SessionModeUpdated {
                session_id: sid,
                connect_req_id,
                mode_seq: 1,
                mysql_quote_mode: None,
                mysql_grid_quote_mode: None,
                postgres_session_mode: Some(older_mode),
            },
            &mut tx,
        );
        state.handle_worker_event(
            WorkerEvent::QueryCompleted {
                session_id: sid,
                tab_id: tid_a,
                req_id: RequestId::new(10),
                result: Ok(QueryBatchResult {
                    results: Vec::new(),
                    total_elapsed_ms: 1,
                    cancelled: false,
                }),
                logs: Vec::new(),
                recorded_history: None,
            },
            &mut tx,
        );

        let Some(cur) = state.sessions.get(&sid) else {
            panic!("missing session");
        };
        assert_eq!(cur.postgres_session_mode(), Some(newer_mode));
        assert_eq!(
            cur.status.as_connected().map(|c| c.mode_seq),
            Some(2)
        );
        assert_eq!(conn_id, cur.profile.id);
    }

    #[test]
    fn restored_saved_query_tabs_reconcile_only_when_library_load_succeeds() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let store_data = crate::scenes::sample_store_data();
        let conn_id = store_data.connections[0].id;
        let clean_id = SavedQueryId::new();
        let dirty_id = SavedQueryId::new();
        let deleted_id = SavedQueryId::new();

        let ws_dir = dir.path().join("workspaces");
        let mut s = AppState::init_in_memory(store_data);
        s.persist_enabled = true;
        s.store_path = dir.path().join("connections.json");
        s.settings_path = dir.path().join("settings.json");
        s.workspace_state_dir = Some(ws_dir.clone());
        let mut tx = Tx::default();
        s.start_or_focus_connection(conn_id, None, None, &mut tx);
        let Some(sess) = s.active_session_mut() else { panic!("session") };
        sess.saved_queries = vec![
            SavedQuery {
                id: clean_id,
                connection_id: Some(conn_id),
                folder: None,
                name: "Clean".to_owned(),
                sql: "SELECT 1".to_owned(),
                updated_at: chrono::Utc::now(),
            },
            SavedQuery {
                id: dirty_id,
                connection_id: Some(conn_id),
                folder: None,
                name: "Dirty".to_owned(),
                sql: "SELECT 2".to_owned(),
                updated_at: chrono::Utc::now(),
            },
            SavedQuery {
                id: deleted_id,
                connection_id: Some(conn_id),
                folder: None,
                name: "Deleted".to_owned(),
                sql: "SELECT 3".to_owned(),
                updated_at: chrono::Utc::now(),
            },
        ];
        s.open_saved_query(clean_id, &mut tx);
        s.open_saved_query(dirty_id, &mut tx);
        s.active_query_editor_mut().text = "SELECT 2 -- local edit".to_owned();
        s.open_saved_query(deleted_id, &mut tx);
        s.flush_all_workspace_states();
        let Some(active_sid) = s.active_session().map(|sess| sess.id) else { panic!("session id") };

        // Failed library load must NOT detach saved query links or wipe loaded lists.
        let existing_history = vec![tb_core::QueryHistoryEntry {
            id: 1,
            connection_id: Some(conn_id),
            connection_name: "Greendale".to_owned(),
            database_name: Some("greendale".to_owned()),
            sql: "SELECT * FROM study_groups".to_owned(),
            executed_at: chrono::Utc::now(),
            duration_ms: 4,
            rows_count: Some(1),
            error: None,
        }];
        if let Some(sess) = s.active_session_mut() {
            sess.query_history = existing_history;
        }
        // Reapplying a profile replaces the session via insert_session before LoadQueryLibrary runs.
        s.apply_updated_profile_to_session(active_sid, Some("greendale".to_owned()), &mut tx);
        s.handle_worker_event(
            WorkerEvent::QueryLibraryLoaded {
                session_id: active_sid,
                saved_queries: Vec::new(),
                saved_queries_loaded: false,
                history: Vec::new(),
                history_loaded: false,
                error: Some("Database locked".to_owned()),
            },
            &mut tx,
        );
        assert!(s.status_notice.as_ref().is_some_and(|n| n.is_error && n.message.contains("Database locked")));
        let Some(sess_after_fail) = s.active_session() else { panic!("session") };
        assert_eq!(sess_after_fail.saved_queries.len(), 3);
        assert_eq!(sess_after_fail.query_history.len(), 1);
        let linked_count = s
            .active_session()
            .map(|sess| {
                sess.tabs
                    .iter()
                    .filter_map(WorkspaceTab::as_query)
                    .filter(|q| q.saved_query_id.is_some())
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(linked_count, 3);

        // Successful library load reconciles clean, dirty, and deleted tabs.
        s.handle_worker_event(
            WorkerEvent::QueryLibraryLoaded {
                session_id: active_sid,
                saved_queries: vec![
                    SavedQuery {
                        id: clean_id,
                        connection_id: Some(conn_id),
                        folder: None,
                        name: "Clean Renamed".to_owned(),
                        sql: "SELECT 10".to_owned(),
                        updated_at: chrono::Utc::now(),
                    },
                    SavedQuery {
                        id: dirty_id,
                        connection_id: Some(conn_id),
                        folder: None,
                        name: "Dirty Renamed".to_owned(),
                        sql: "SELECT 20".to_owned(),
                        updated_at: chrono::Utc::now(),
                    },
                ],
                saved_queries_loaded: true,
                history: Vec::new(),
                history_loaded: true,
                error: None,
            },
            &mut tx,
        );
        let Some(sess) = s.active_session() else { panic!("session") };
        let queries: Vec<_> = sess.tabs.iter().filter_map(WorkspaceTab::as_query).collect();
        assert_eq!(queries[0].title, "Clean Renamed");
        assert_eq!(queries[0].editor.text, "SELECT 10");
        assert_eq!(queries[0].saved_snapshot, "SELECT 10");
        assert!(!queries[0].is_dirty());
        assert_eq!(queries[1].title, "Dirty Renamed");
        assert_eq!(queries[1].editor.text, "SELECT 2 -- local edit");
        assert_eq!(queries[1].saved_snapshot, "SELECT 20");
        assert!(queries[1].is_dirty());
        assert_eq!(queries[2].saved_query_id, None);
        assert_eq!(queries[2].saved_snapshot, "");
        assert_eq!(queries[2].editor.text, "SELECT 3");
        assert!(queries[2].is_dirty());

        // Persisted state reflects reconciliation.
        let store = WorkspaceStateStore::at(ws_dir);
        let saved = match store.load(conn_id) {
            Ok(state) => state,
            Err(err) => panic!("reload workspace state: {err}"),
        };
        let scope = workspace_scope_key(sess.profile.engine, sess.current_database_name()).unwrap_or_default();
        let Some(db_state) = saved.database(&scope) else { panic!("missing scope") };
        assert_eq!(db_state.query_tabs[0].title, "Clean Renamed");
        assert_eq!(db_state.query_tabs[0].sql, "SELECT 10");
        assert_eq!(db_state.query_tabs[1].saved_snapshot, "SELECT 20");
        assert_eq!(db_state.query_tabs[2].saved_query_id, None);
    }

    #[test]
    fn refresh_active_query_result_skips_dml_and_preserves_siblings_on_confirm() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let Some((_, scene)) = crate::scenes::SCENES.iter().find(|(name, _)| *name == "workspace-sql-editor-dark")
            else { panic!("missing SQL scene") };
        scene(&mut s);

        let Some(sess) = s.active_session_mut() else { panic!("session") };
        sess.profile.safety = SafetyPolicy::ConfirmWrites;
        let Some(q) = sess.active_query_tab_mut() else { panic!("query") };
        let initial_results = q.results.len();
        assert!(initial_results >= 2);
        let mut dml = q.results[0].statement.clone();
        dml.sql = "DELETE FROM public.students WHERE id = 1".to_owned();
        dml.has_result_set = false;
        dml.columns.clear();
        dml.rows.clear();
        dml.raw_rows.clear();
        dml.rows_affected = Some(1);
        q.results[1].statement = dml;
        q.active_result = 1;

        s.refresh_active_query_result();
        assert!(matches!(s.overlay, OverlayState::None));
        let Some(q) = s.active_session().and_then(SessionState::active_query_tab) else { panic!("query") };
        assert!(!q.results[1].refreshing);
        assert!(q.results[1].refresh_req_id.is_none());

        let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) else { panic!("query") };
        let mut returning = q.results[0].statement.clone();
        returning.sql = "WITH d AS (DELETE FROM public.students WHERE id = 1 RETURNING *) SELECT * FROM d".to_owned();
        q.results[1].statement = returning;
        q.active_result = 1;
        let result_gen = q.result_gen;

        s.refresh_active_query_result();
        assert!(matches!(
            &s.overlay,
            OverlayState::SafetyConfirm(m)
                if matches!(
                    &m.pending,
                    PendingProtectedAction::RefreshQueryResult { result_idx: 1, result_gen: g, .. }
                        if *g == result_gen
                )
        ));
        s.confirm_safety_modal();
        let Some(q) = s.active_session().and_then(SessionState::active_query_tab) else { panic!("query") };
        assert!(!q.running);
        assert_eq!(q.results.len(), initial_results);
        assert!(q.results[1].refreshing);
        assert!(q.results[1].refresh_req_id.is_some());

        let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) else { panic!("query") };
        q.results[1].refreshing = false;
        q.results[1].refresh_req_id = None;
        s.refresh_active_query_result();
        assert!(matches!(s.overlay, OverlayState::SafetyConfirm(_)));
        let Some(q) = s.active_session_mut().and_then(SessionState::active_query_tab_mut) else { panic!("query") };
        q.result_gen += 1;
        s.confirm_safety_modal();
        assert!(s.status_notice.as_ref().is_some_and(|n| n.is_error && n.message.contains("changed before confirmation")));
        let Some(q) = s.active_session().and_then(SessionState::active_query_tab) else { panic!("query") };
        assert!(!q.results[1].refreshing);
    }

    #[test]
    fn saved_query_mutated_preserves_lists_on_reload_failure_and_syncs_sibling_tabs() {
        let store_data = crate::scenes::sample_store_data();
        let conn_a = store_data.connections[0].id;
        let profile_a = store_data.connections[0].clone();
        let profile_b = store_data.connections[1].clone();
        let mut s = AppState::init_in_memory(store_data);
        let mut tx = Tx::default();

        let existing_id = SavedQueryId::new();
        let shared_id = SavedQueryId::new();
        let now = chrono::Utc::now();
        let existing_q = SavedQuery {
            id: existing_id,
            connection_id: Some(conn_a),
            folder: None,
            name: "Roster".to_owned(),
            sql: "SELECT * FROM students".to_owned(),
            updated_at: now,
        };
        let shared_q = SavedQuery {
            id: shared_id,
            connection_id: None,
            folder: None,
            name: "Study Rooms".to_owned(),
            sql: "SELECT 1".to_owned(),
            updated_at: now,
        };

        let sid_a1 = s.alloc_session_id();
        let sid_a2 = s.alloc_session_id();
        let sid_b = s.alloc_session_id();
        let tab_a1 = s.alloc_tab_id();
        let tab_a2_clean = s.alloc_tab_id();
        let tab_a2_dirty = s.alloc_tab_id();
        let tab_b = s.alloc_tab_id();

        let mut sess_a1 = SessionState::new(sid_a1, profile_a.clone(), RequestId::new(1));
        sess_a1.saved_queries = vec![existing_q.clone(), shared_q.clone()];
        sess_a1.tabs.push(WorkspaceTab::new_query(tab_a1, shared_q.name.clone(), shared_q.sql.clone(), Some(shared_q.id)));
        sess_a1.active_tab = Some(tab_a1);

        let mut sess_a2 = SessionState::new(sid_a2, profile_a, RequestId::new(2));
        sess_a2.saved_queries = vec![existing_q.clone(), shared_q.clone()];
        sess_a2.tabs.push(WorkspaceTab::new_query(tab_a2_clean, shared_q.name.clone(), shared_q.sql.clone(), Some(shared_q.id)));
        let mut dirty_tab = WorkspaceTab::new_query(tab_a2_dirty, shared_q.name.clone(), shared_q.sql.clone(), Some(shared_q.id));
        if let Some(q) = dirty_tab.as_query_mut() {
            q.editor.text = "SELECT 1 -- troy edit".to_owned();
        }
        sess_a2.tabs.push(dirty_tab);

        let mut sess_b = SessionState::new(sid_b, profile_b, RequestId::new(3));
        sess_b.saved_queries = vec![shared_q.clone()];
        sess_b.tabs.push(WorkspaceTab::new_query(tab_b, shared_q.name.clone(), shared_q.sql.clone(), Some(shared_q.id)));

        s.sessions.insert(sid_a1, sess_a1);
        s.sessions.insert(sid_a2, sess_a2);
        s.sessions.insert(sid_b, sess_b);
        s.screen = Screen::Workspace(sid_a1);

        // Save succeeds while follow-up list reload fails: preserve existing entries and sync sibling tabs.
        let updated_shared = SavedQuery {
            id: shared_id,
            connection_id: None,
            folder: None,
            name: "Study Rooms v2".to_owned(),
            sql: "SELECT 2".to_owned(),
            updated_at: now + chrono::Duration::seconds(1),
        };
        s.handle_worker_event(
            WorkerEvent::SavedQueryMutated {
                session_id: sid_a1,
                tab_id: Some(tab_a1),
                saved: Some(updated_shared.clone()),
                saved_queries: Vec::new(),
                saved_queries_loaded: false,
                error: None,
            },
            &mut tx,
        );
        assert!(s.sessions[&sid_a1].saved_queries.iter().any(|q| q.id == existing_id));
        assert!(s.sessions[&sid_a2].saved_queries.iter().any(|q| q.id == existing_id));
        assert!(s.sessions[&sid_a2].saved_queries.iter().any(|q| q.id == shared_id && q.name == "Study Rooms v2"));
        assert!(s.sessions[&sid_b].saved_queries.iter().any(|q| q.id == shared_id && q.name == "Study Rooms v2"));

        let Some(clean) = s.sessions[&sid_a2].tabs.iter().find(|t| t.id == tab_a2_clean).and_then(WorkspaceTab::as_query) else { panic!("clean tab") };
        assert_eq!(clean.title, "Study Rooms v2");
        assert_eq!(clean.editor.text, "SELECT 2");
        assert_eq!(clean.saved_snapshot, "SELECT 2");
        assert!(!clean.is_dirty());

        let Some(dirty) = s.sessions[&sid_a2].tabs.iter().find(|t| t.id == tab_a2_dirty).and_then(WorkspaceTab::as_query) else { panic!("dirty tab") };
        assert_eq!(dirty.title, "Study Rooms v2");
        assert_eq!(dirty.editor.text, "SELECT 1 -- troy edit");
        assert_eq!(dirty.saved_snapshot, "SELECT 2");
        assert!(dirty.is_dirty());

        // Narrowing a global query to conn_a detaches the open tab on conn_b.
        let scoped_shared = SavedQuery {
            connection_id: Some(conn_a),
            updated_at: now + chrono::Duration::seconds(2),
            ..updated_shared
        };
        s.handle_worker_event(
            WorkerEvent::SavedQueryMutated {
                session_id: sid_a1,
                tab_id: Some(tab_a1),
                saved: Some(scoped_shared),
                saved_queries: Vec::new(),
                saved_queries_loaded: false,
                error: None,
            },
            &mut tx,
        );
        assert!(!s.sessions[&sid_b].saved_queries.iter().any(|q| q.id == shared_id));
        let Some(other_tab) = s.sessions[&sid_b].tabs.iter().find(|t| t.id == tab_b).and_then(WorkspaceTab::as_query) else { panic!("tab_b") };
        assert_eq!(other_tab.saved_query_id, None);
        assert!(other_tab.saved_snapshot.is_empty());
    }

    #[test]
    fn can_close_blocks_app_and_restart_during_pending_profile_mutations() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let mut tx = Tx::default();
        let profile = ConnectionProfile::new_sqlite("Greendale", "/tmp/greendale.db");
        let sid = s.alloc_session_id();
        let tid = s.alloc_tab_id();
        let mut session = SessionState::new(sid, profile.clone(), RequestId::new(1));
        session.tabs.push(WorkspaceTab::new_query(tid, "Q".to_owned(), String::new(), None));
        s.sessions.insert(sid, session);

        s.pending_profile_save = Some(PendingProfileSave {
            req_id: RequestId::new(2),
            profile: profile.clone(),
            previous_profile: None,
            previous_folders: Vec::new(),
            next_store: StoreData::default(),
            connect_after: false,
            password_mutated: true,
            deleting_credential: false,
            cancelled: false,
        });
        assert_eq!(s.handle_close_request(&mut tx), rune::CloseResponse::Defer);
        assert_eq!(s.handle_quit_request(QuitReason::User, &mut tx), QuitResponse::Defer);
        s.status_notice = None;
        assert!(!s.can_close(&CloseRequest::new(CloseTarget::Restart), &mut tx));
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| n.is_error && n.message.contains("connection save"))
        );
        assert!(s.can_close(&CloseRequest::new(CloseTarget::Tab(sid, tid)), &mut tx));

        s.pending_profile_save = None;
        s.pending_profile_delete = Some(PendingProfileDelete {
            req_id: RequestId::new(3),
            connection_id: profile.id,
            connection_name: profile.name.clone(),
            previous_profile: profile,
            previous_folders: Vec::new(),
            next_store: StoreData::default(),
        });
        assert_eq!(s.handle_close_request(&mut tx), rune::CloseResponse::Defer);
        assert_eq!(s.handle_quit_request(QuitReason::User, &mut tx), QuitResponse::Defer);
        s.status_notice = None;
        assert!(!s.can_close(&CloseRequest::new(CloseTarget::Restart), &mut tx));
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| n.is_error && n.message.contains("connection deletion"))
        );
    }

    #[test]
    fn handle_update_event_recovers_from_restart_failure() {
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let mut tx = Tx::default();
        s.update.snapshot.status = UpdateStatus::Installing {
            version: "0.6.9".to_owned(),
        };
        let ready = tb_update::UpdateSnapshot {
            status: UpdateStatus::Ready {
                version: "0.6.9".to_owned(),
                notes_url: None,
                highlights: Vec::new(),
            },
            automatic: true,
            last_check: None,
        };
        s.handle_update_event(UpdateHostEvent::Changed(ready.clone()), &mut tx);
        s.handle_update_event(
            UpdateHostEvent::RestartFailed("Couldn't restart to install the update. Try again.".to_owned()),
            &mut tx,
        );
        assert_eq!(s.update.snapshot, ready);
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| n.is_error && n.message.contains("Couldn't restart"))
        );
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn corrupt_settings_backed_up_on_explicit_save_and_skipped_for_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let corrupt = b"{greendale corrupt";
        std::fs::write(&path, corrupt).expect("write corrupt settings");

        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        s.persist_enabled = true;
        s.load_settings_from(path.clone());
        assert!(s.settings_load_failed);
        assert!(s.settings_save_error.is_some());

        s.finish_session_rail_drag();
        s.reset_session_rail_width();
        assert_eq!(std::fs::read(&path).expect("still corrupt"), corrupt);

        s.set_record_query_history(false);
        assert!(!s.settings_load_failed);
        assert!(s.settings_save_error.is_none());
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("settings.json.backup-"))
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).expect("read backup"), corrupt);
        assert!(
            !SettingsStore::at(path)
                .load()
                .expect("reloaded settings")
                .record_query_history
        );
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn flush_session_workspace_state_keeps_dirty_flag_on_save_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        s.persist_enabled = true;
        s.workspace_state_dir = Some(dir.path().to_path_buf());

        let profile = ConnectionProfile::new_sqlite("Greendale", ":memory:");
        let conn_id = profile.id;
        let sid = s.alloc_session_id();
        let tid = s.alloc_tab_id();
        let mut session = SessionState::new(sid, profile, RequestId::new(1));
        session.workspace_scope = Some("sqlite".to_owned());
        session.tabs.push(WorkspaceTab::new_query(
            tid,
            "Q".to_owned(),
            "SELECT 'troy'".to_owned(),
            None,
        ));
        session.workspace_dirty = false;
        s.sessions.insert(sid, session);
        s.workspace_states.insert(conn_id, ConnectionWorkspaceState::default());

        let blocked_path = dir.path().join(format!("{conn_id}.json"));
        std::fs::create_dir(&blocked_path).expect("block workspace file with dir");
        s.flush_session_workspace_state(sid);
        assert!(s.sessions[&sid].workspace_dirty);
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| n.is_error && n.message.contains("Failed to autosave"))
        );

        std::fs::remove_dir(&blocked_path).expect("unblock workspace file");
        s.flush_dirty_workspace_states();
        assert!(!s.sessions[&sid].workspace_dirty);
        assert!(blocked_path.is_file());
    }

    #[test]
    fn shrinking_columns_downgrades_cell_selection_and_clears_oob_editor() {
        let cols_3 = [
            ColumnMeta {
                name: "id".to_owned(),
                data_type: "int4".to_owned(),
                udt_name: "int4".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "name".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: true,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
            ColumnMeta {
                name: "note".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: true,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            },
        ];
        let cols_2 = cols_3[..2].to_vec();
        let row_2 = vec![CellValue::Int(1), CellValue::Text("Abed".to_owned())];

        let mut tab = TableTabState::new(
            TabId::new(1),
            DbEngine::Postgres,
            "public".to_owned(),
            "students".to_owned(),
            DbObjectKind::Table,
            None,
            None,
        );
        tab.staged
            .stage_cell_edit_with_raw(0, &row_2, None, 1, StagedCellValue::Literal("Troy".to_owned()));
        tab.selection = GridSelection::Cell(RowKey::Existing(0), 2);
        tab.editing_cell = Some(ActiveCellEdit {
            row_key: RowKey::Existing(0),
            col_idx: 2,
            edit: TextEdit::new("study"),
            origin: EditOrigin::Literal,
        });
        tab.apply_page(
            TablePage {
                columns: cols_2.clone(),
                rows: vec![row_2.clone()],
                raw_rows: Vec::new(),
                offset: 0,
                limit: 100,
                has_more: false,
                foreign_keys: Vec::new(),
                total_rows_estimate: Some(1),
                total_is_exact: true,
                elapsed_ms: 1,
                transaction_support: TableTransactionSupport::Supported,
            },
            false,
        );
        assert_eq!(tab.selection, GridSelection::Row(RowKey::Existing(0)));
        assert!(tab.editing_cell.is_none());
        assert!(tab.staged.has_changes());

        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        let Some((_, scene)) = crate::scenes::SCENES.iter().find(|(name, _)| *name == "workspace-sql-editor-dark")
            else { panic!("missing SQL scene") };
        scene(&mut s);
        let Some(res) = s
            .active_session_mut()
            .and_then(SessionState::active_query_tab_mut)
            .and_then(|q| q.results.get_mut(0))
            else { panic!("missing query result") };
        res.staged
            .stage_cell_edit_with_raw(0, &row_2, None, 1, StagedCellValue::Literal("Troy".to_owned()));
        res.selection = GridSelection::Cell(RowKey::Existing(0), 2);
        res.editing_cell = Some(ActiveCellEdit {
            row_key: RowKey::Existing(0),
            col_idx: 2,
            edit: TextEdit::new("room"),
            origin: EditOrigin::Literal,
        });
        let mut stmt = res.statement.clone();
        stmt.columns = cols_2;
        stmt.rows = vec![row_2];
        stmt.raw_rows.clear();
        res.apply_refreshed_statement(DbEngine::Postgres, stmt, false);
        assert_eq!(res.selection, GridSelection::Row(RowKey::Existing(0)));
        assert!(res.editing_cell.is_none());
        assert!(res.staged.has_changes());
    }

    fn drain_worker_events_in_test(s: &mut AppState) {
        let mut tx = Tx::default();
        s.apply_worker_events(&mut tx);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn async_settings_saves_deduplicate_corrupt_backup_and_preserve_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let corrupt = b"{greendale broken settings";
        std::fs::write(&path, corrupt).expect("write corrupt settings");

        let connector: crate::worker::SessionConnector = std::sync::Arc::new(|_, _, _| {
            Box::pin(async { Err(DbError::ConnectionFailed("unused".to_owned())) })
        });
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        s.store_path = dir.path().join("connections.json");
        s.persist_enabled = true;
        s.worker = Some(crate::worker::WorkerBridge::spawn_with_connector(connector).expect("worker"));
        s.load_settings_from(path.clone());
        assert!(s.settings_load_failed);

        let mut tx = Tx::default();
        s.set_appearance(ColorScheme::Light, &mut tx);
        s.set_record_query_history(true);
        assert!(s.has_pending_settings_save());
        assert!(s.worker.as_ref().expect("worker").flush_file_writes());
        drain_worker_events_in_test(&mut s);

        assert!(!s.has_pending_settings_save());
        assert!(!s.settings_load_failed);
        assert!(s.settings_save_error.is_none());
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("settings.json.backup-"))
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).expect("read backup"), corrupt);

        let reloaded = SettingsStore::at(path).load().expect("reload settings");
        assert_eq!(reloaded.appearance, AppearancePreference::Light);
        assert!(reloaded.record_query_history);
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn async_workspace_autosave_retries_after_error_and_serializes_delete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let connector: crate::worker::SessionConnector = std::sync::Arc::new(|_, _, _| {
            Box::pin(async { Err(DbError::ConnectionFailed("unused".to_owned())) })
        });
        let profile = ConnectionProfile::new_sqlite("Greendale", ":memory:");
        let conn_id = profile.id;
        let mut s = AppState::init_in_memory(StoreData {
            connections: vec![profile.clone()],
            ..StoreData::default()
        });
        s.store_path = dir.path().join("connections.json");
        s.persist_enabled = true;
        s.workspace_state_dir = Some(dir.path().to_path_buf());
        s.worker = Some(crate::worker::WorkerBridge::spawn_with_connector(connector).expect("worker"));

        let sid = s.alloc_session_id();
        let tid = s.alloc_tab_id();
        let mut session = SessionState::new(sid, profile, RequestId::new(1));
        session.workspace_scope = Some("sqlite".to_owned());
        session.tabs.push(WorkspaceTab::new_query(
            tid,
            "Q".to_owned(),
            "SELECT 'abed'".to_owned(),
            None,
        ));
        session.active_tab = Some(tid);
        session.workspace_dirty = true;
        s.sessions.insert(sid, session);
        s.workspace_states.insert(conn_id, ConnectionWorkspaceState::default());

        let ws_path = dir.path().join(format!("{conn_id}.json"));
        std::fs::create_dir(&ws_path).expect("block workspace file with dir");
        s.flush_session_workspace_state(sid);
        assert!(s.worker.as_ref().expect("worker").flush_file_writes());
        // Unread save failure must be reconciled by flush_all_workspace_states and retried.
        std::fs::remove_dir(&ws_path).expect("unblock workspace file");
        s.flush_all_workspace_states();
        assert!(!s.sessions[&sid].workspace_dirty);
        assert!(ws_path.is_file());

        // Enqueue a save immediately followed by deleting the connection; delete must win.
        let tab = s
            .sessions
            .get_mut(&sid)
            .and_then(SessionState::active_query_tab_mut)
            .expect("active query tab");
        tab.editor = TextEdit::new("SELECT 'troy'");
        s.flush_session_workspace_state(sid);
        assert!(s.latest_workspace_save_req.contains_key(&conn_id));
        s.delete_connection(conn_id);
        assert!(!s.latest_workspace_save_req.contains_key(&conn_id));
        assert!(s.worker.as_ref().expect("worker").flush_file_writes());
        drain_worker_events_in_test(&mut s);
        assert!(!ws_path.exists());
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn async_export_renders_and_writes_on_worker_and_handles_write_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("greendale.csv");
        let connector: crate::worker::SessionConnector = std::sync::Arc::new(|_, _, _| {
            Box::pin(async { Err(DbError::ConnectionFailed("unused".to_owned())) })
        });
        let mut s = AppState::init_in_memory(crate::scenes::sample_store_data());
        s.worker = Some(crate::worker::WorkerBridge::spawn_with_connector(connector).expect("worker"));

        let modal = ExportModalState {
            engine: DbEngine::Sqlite,
            source_label: "students".to_owned(),
            scope: ExportScope::Query { total_rows_seen: 1 },
            excludes_staged_edits: false,
            schema: None,
            table_name: TextEdit::new("students"),
            columns: vec![ColumnMeta {
                name: "full_name".to_owned(),
                data_type: "text".to_owned(),
                udt_name: "text".to_owned(),
                nullable: false,
                default_expr: None,
                is_primary_key: false,
                is_unique: false,
                comment: None,
                foreign_key: None,
            }],
            rows: vec![vec![CellValue::Text("Troy Barnes".to_owned())]],
            format: ExportFormat::Csv,
            exporting_req: None,
        };
        s.overlay = OverlayState::Export(Box::new(modal.clone()));
        s.dispatch_export_to_file(out_path.clone(), ExportFormat::Csv, "students".to_owned());
        assert!(matches!(&s.overlay, OverlayState::Export(m) if m.exporting_req.is_some()));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while matches!(s.overlay, OverlayState::Export(_)) && std::time::Instant::now() < deadline {
            drain_worker_events_in_test(&mut s);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(s.overlay, OverlayState::None));
        assert!(
            std::fs::read_to_string(&out_path)
                .expect("read export")
                .contains("Troy Barnes")
        );
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| !n.is_error && n.message.contains("Exported 1 rows"))
        );

        let blocked_dir = dir.path().join("blocked_export");
        std::fs::create_dir(&blocked_dir).expect("create blocking dir");
        s.overlay = OverlayState::Export(Box::new(modal.clone()));
        s.dispatch_export_to_file(blocked_dir, ExportFormat::Csv, "students".to_owned());
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while matches!(&s.overlay, OverlayState::Export(m) if m.exporting_req.is_some())
            && std::time::Instant::now() < deadline
        {
            drain_worker_events_in_test(&mut s);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(&s.overlay, OverlayState::Export(m) if m.exporting_req.is_none()));
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| n.is_error && n.message.contains("Failed to write export file:"))
        );

        // Shutdown flush must drain in-flight exports even without polling.
        let quit_path = dir.path().join("quit-export.csv");
        s.overlay = OverlayState::Export(Box::new(modal));
        s.dispatch_export_to_file(quit_path.clone(), ExportFormat::Csv, "students".to_owned());
        s.flush_all_workspace_states();
        assert!(quit_path.is_file());
        assert!(
            std::fs::read_to_string(&quit_path)
                .expect("read quit export")
                .contains("Troy Barnes")
        );
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn async_closed_session_failed_save_retries_on_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let connector: crate::worker::SessionConnector = std::sync::Arc::new(|_, _, _| {
            Box::pin(async { Err(DbError::ConnectionFailed("unused".to_owned())) })
        });
        let profile = ConnectionProfile::new_sqlite("Greendale", ":memory:");
        let conn_id = profile.id;
        let mut s = AppState::init_in_memory(StoreData {
            connections: vec![profile.clone()],
            ..StoreData::default()
        });
        s.store_path = dir.path().join("connections.json");
        s.persist_enabled = true;
        s.workspace_state_dir = Some(dir.path().to_path_buf());
        s.worker = Some(crate::worker::WorkerBridge::spawn_with_connector(connector).expect("worker"));

        let sid = s.alloc_session_id();
        let tid = s.alloc_tab_id();
        let mut session = SessionState::new(sid, profile, RequestId::new(1));
        session.workspace_scope = Some("sqlite".to_owned());
        session.tabs.push(WorkspaceTab::new_query(
            tid,
            "Q".to_owned(),
            "SELECT 'britta'".to_owned(),
            None,
        ));
        session.active_tab = Some(tid);
        s.sessions.insert(sid, session);
        s.workspace_states.insert(conn_id, ConnectionWorkspaceState::default());

        let ws_path = dir.path().join(format!("{conn_id}.json"));
        std::fs::create_dir(&ws_path).expect("block workspace file with dir");
        let mut tx = Tx::default();
        s.close_session(sid, &mut tx);
        assert!(!s.sessions.contains_key(&sid));
        assert!(s.latest_workspace_save_req.contains_key(&conn_id));
        assert!(s.worker.as_ref().expect("worker").flush_file_writes());

        std::fs::remove_dir(&ws_path).expect("unblock workspace file");
        s.flush_all_workspace_states();
        assert!(ws_path.is_file());
        let loaded = WorkspaceStateStore::at(dir.path().to_path_buf())
            .load(conn_id)
            .expect("load retried workspace state");
        assert_eq!(
            loaded
                .database("sqlite")
                .expect("sqlite scope")
                .query_tabs[0]
                .sql,
            "SELECT 'britta'"
        );
        assert!(!s.workspace_persist_failed.contains(&conn_id));

        // Dead-worker / synchronous fallback must also cache next_state on close failure.
        s.worker = None;
        let profile2 = ConnectionProfile::new_sqlite("Greendale Sync", ":memory:");
        let conn_id2 = profile2.id;
        s.connections.push(profile2.clone());
        let sid2 = s.alloc_session_id();
        let tid2 = s.alloc_tab_id();
        let mut session2 = SessionState::new(sid2, profile2, RequestId::new(2));
        session2.workspace_scope = Some("sqlite".to_owned());
        session2.tabs.push(WorkspaceTab::new_query(
            tid2,
            "Q2".to_owned(),
            "SELECT 'annie'".to_owned(),
            None,
        ));
        session2.active_tab = Some(tid2);
        s.sessions.insert(sid2, session2);
        s.workspace_states.insert(conn_id2, ConnectionWorkspaceState::default());

        let ws_path2 = dir.path().join(format!("{conn_id2}.json"));
        std::fs::create_dir(&ws_path2).expect("block second workspace file with dir");
        s.close_session(sid2, &mut tx);
        assert!(!s.sessions.contains_key(&sid2));
        assert!(s.workspace_persist_failed.contains(&conn_id2));

        std::fs::remove_dir(&ws_path2).expect("unblock second workspace file");
        s.flush_all_workspace_states();
        assert!(ws_path2.is_file());
        let loaded2 = WorkspaceStateStore::at(dir.path().to_path_buf())
            .load(conn_id2)
            .expect("load retried sync workspace state");
        assert_eq!(
            loaded2
                .database("sqlite")
                .expect("sqlite scope")
                .query_tabs[0]
                .sql,
            "SELECT 'annie'"
        );
        assert!(!s.workspace_persist_failed.contains(&conn_id2));
    }
}
