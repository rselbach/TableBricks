use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rune::Waker;
use rune::credentials::Credentials;
use tb_core::engine::{connect_session, test_connection};
use tb_core::{
    AccentColor, AppSettings, CellValue, ColumnMeta, ColumnSummary, ConnectionId, ConnectionProfile,
    ConnectionWorkspaceState, DatabaseInfo, DbEngine, DbError, DbObject, DbSession, EnvTag, ExecutedSql, ExplainPlan,
    ExportFormat, FkLookupComponent, FkPeekRow, ForeignKeyRef, MysqlQuoteMode, NewHistoryEntry, PageRequest,
    PasswordMode, PostgresSessionMode, QueryBatchResult, QueryHistoryEntry, QueryStatementResult, QueryStore,
    RequestId, SafetyDecision, SafetyPolicy, SavedQuery, SavedQueryId, SchemaInfo, ServerInfo, SessionId,
    SettingsStore, SqlSessionMode, StagedCommitBatch, TabId, TablePage, TableStructure, TransactionOutcome,
    WorkspaceStateStore, atomic_write_bytes, batch_sets_credentials_with_session_mode, build_explain_sql_for_engine,
    evaluate_sql_safety_for_engine_with_session_mode, export_rows_for_engine, trim_sql_whitespace_for_engine,
};

pub(crate) const QUERY_HISTORY_LIMIT: usize = 200;
const REDACTED_HISTORY_QUERY_ERROR: &str = "Query failed";

pub type ConnectSessionFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Arc<dyn DbSession>, Vec<ExecutedSql>), DbError>> + Send>,
>;

pub type SessionConnector =
    Arc<dyn Fn(ConnectionProfile, Option<String>, Option<String>) -> ConnectSessionFuture + Send + Sync>;

fn default_session_connector() -> SessionConnector {
    Arc::new(|profile, password, database| {
        Box::pin(async move {
            connect_session(&profile, password.as_deref(), database.as_deref()).await
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryDeletion {
    SavedQuery(SavedQueryId),
    ConnectionHistory(ConnectionId),
}

#[derive(Debug)]
pub enum WorkerCmd {
    Connect {
        session_id: SessionId,
        req_id: RequestId,
        profile: ConnectionProfile,
        prompt_password: Option<String>,
        database: Option<String>,
        preferred_schema: Option<String>,
    },
    UpdateSessionMetadata {
        session_id: SessionId,
        name: String,
        folder: Option<String>,
        color: AccentColor,
    },
    SelectDatabase {
        session_id: SessionId,
        req_id: RequestId,
        profile: ConnectionProfile,
        prompt_password: Option<String>,
        database: String,
    },
    SelectSchema {
        session_id: SessionId,
        req_id: RequestId,
        connect_req_id: RequestId,
        schema: String,
    },
    LoadColumns {
        session_id: SessionId,
        req_id: RequestId,
        connect_req_id: RequestId,
        schema: String,
        object: String,
    },
    ReloadWorkspace {
        session_id: SessionId,
        req_id: RequestId,
        connect_req_id: RequestId,
        active_schema: Option<String>,
    },
    FetchTablePage {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        connect_req_id: RequestId,
        request: PageRequest,
    },
    DescribeTable {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        connect_req_id: RequestId,
        schema: String,
        table: String,
    },
    ExecuteSql {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        engine: DbEngine,
        connect_req_id: RequestId,
        connection_id: ConnectionId,
        connection_name: String,
        database: Option<String>,
        statements: Vec<String>,
        executed_sql_text: String,
        row_limit: Option<usize>,
        record_history: bool,
        expected_sql_mode: SqlSessionMode,
    },
    CancelQuery {
        session_id: SessionId,
        req_id: RequestId,
    },
    LoadQueryLibrary {
        session_id: SessionId,
        connection_id: ConnectionId,
    },
    SaveQuery {
        session_id: SessionId,
        tab_id: Option<TabId>,
        session_connection_id: ConnectionId,
        connection_id: Option<ConnectionId>,
        id: Option<SavedQueryId>,
        folder: Option<String>,
        name: String,
        sql: String,
    },
    DeleteFromLibrary(LibraryDeletion),
    Disconnect {
        session_id: SessionId,
    },
    TestConnection {
        req_id: RequestId,
        profile: ConnectionProfile,
        password_override: Option<String>,
    },
    SaveCredential {
        req_id: RequestId,
        connection_id: ConnectionId,
        service: String,
        account: String,
        secret: String,
    },
    DeleteCredential {
        req_id: RequestId,
        connection_id: ConnectionId,
        service: String,
    },
    LoadCredentialForEdit {
        req_id: RequestId,
        connection_id: ConnectionId,
        service: String,
    },
    CommitStagedChanges {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        connect_req_id: RequestId,
        batch: StagedCommitBatch,
    },
    RefreshQueryResult {
        session_id: SessionId,
        tab_id: TabId,
        result_idx: usize,
        req_id: RequestId,
        connect_req_id: RequestId,
        sql: String,
        row_limit: Option<usize>,
        expected_sql_mode: SqlSessionMode,
    },
    ExplainSql {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        connect_req_id: RequestId,
        statement: String,
        analyze: bool,
        expected_sql_mode: SqlSessionMode,
    },
    FetchFkPeek {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        connect_req_id: RequestId,
        fk: ForeignKeyRef,
        components: Vec<FkLookupComponent>,
    },
    SaveSettings {
        req_id: RequestId,
        path: PathBuf,
        settings: AppSettings,
        backup_epoch: Option<u64>,
    },
    SaveWorkspaceState {
        req_id: RequestId,
        dir: PathBuf,
        connection_id: ConnectionId,
        connection_name: String,
        session_id: SessionId,
        state: ConnectionWorkspaceState,
    },
    DeleteWorkspaceState {
        dir: PathBuf,
        connection_id: ConnectionId,
    },
    FlushFileWrites {
        reply: mpsc::SyncSender<()>,
    },
    ExportRows {
        req_id: RequestId,
        path: PathBuf,
        engine: DbEngine,
        format: ExportFormat,
        schema: Option<String>,
        table_name: String,
        columns: Vec<ColumnMeta>,
        rows: Vec<Vec<CellValue>>,
    },
}

#[derive(Debug)]
pub enum WorkerEvent {
    Connected {
        session_id: SessionId,
        req_id: RequestId,
        server_info: ServerInfo,
        mysql_quote_mode: Option<MysqlQuoteMode>,
        mysql_grid_quote_mode: Option<MysqlQuoteMode>,
        postgres_session_mode: Option<PostgresSessionMode>,
        databases: Vec<DatabaseInfo>,
        active_database: Option<String>,
        schemas: Vec<SchemaInfo>,
        active_schema: Option<String>,
        objects: Vec<DbObject>,
        logs: Vec<ExecutedSql>,
    },
    ConnectFailed {
        session_id: SessionId,
        req_id: RequestId,
        error: DbError,
    },
    SessionDisconnected {
        session_id: SessionId,
        connect_req_id: RequestId,
        error: DbError,
    },
    SchemasAndObjectsLoaded {
        session_id: SessionId,
        req_id: RequestId,
        is_db_switch: bool,
        server_version: Option<String>,
        mysql_quote_mode: Option<MysqlQuoteMode>,
        mysql_grid_quote_mode: Option<MysqlQuoteMode>,
        postgres_session_mode: Option<PostgresSessionMode>,
        databases: Vec<DatabaseInfo>,
        active_database: String,
        schemas: Vec<SchemaInfo>,
        active_schema: Option<String>,
        objects: Vec<DbObject>,
        logs: Vec<ExecutedSql>,
    },
    ObjectsLoaded {
        session_id: SessionId,
        req_id: RequestId,
        schema: String,
        objects: Vec<DbObject>,
        logs: Vec<ExecutedSql>,
    },
    ColumnsLoaded {
        session_id: SessionId,
        req_id: RequestId,
        schema: String,
        object: String,
        columns: Result<Vec<ColumnSummary>, DbError>,
        logs: Vec<ExecutedSql>,
    },
    TablePageLoaded {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        result: Result<TablePage, DbError>,
        logs: Vec<ExecutedSql>,
    },
    TableStructureLoaded {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        result: Result<TableStructure, DbError>,
        logs: Vec<ExecutedSql>,
    },
    QueryTick {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        elapsed_ms: u64,
    },
    QueryCompleted {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        result: Result<QueryBatchResult, DbError>,
        logs: Vec<ExecutedSql>,
        recorded_history: Option<QueryHistoryEntry>,
    },
    SessionModeUpdated {
        session_id: SessionId,
        connect_req_id: RequestId,
        mode_seq: u64,
        mysql_quote_mode: Option<MysqlQuoteMode>,
        mysql_grid_quote_mode: Option<MysqlQuoteMode>,
        postgres_session_mode: Option<PostgresSessionMode>,
    },
    QueryLibraryLoaded {
        session_id: SessionId,
        saved_queries: Vec<SavedQuery>,
        saved_queries_loaded: bool,
        history: Vec<QueryHistoryEntry>,
        history_loaded: bool,
        error: Option<String>,
    },
    SavedQueryMutated {
        session_id: SessionId,
        tab_id: Option<TabId>,
        saved: Option<SavedQuery>,
        saved_queries: Vec<SavedQuery>,
        saved_queries_loaded: bool,
        error: Option<String>,
    },
    LibraryDeleted {
        target: LibraryDeletion,
        result: Result<(), String>,
    },
    OperationFailed {
        session_id: SessionId,
        req_id: RequestId,
        error: DbError,
    },
    TestResult {
        req_id: RequestId,
        result: Result<ServerInfo, DbError>,
    },
    CredentialSaved {
        req_id: RequestId,
        connection_id: ConnectionId,
        result: Result<(), String>,
    },
    CredentialDeleted {
        req_id: RequestId,
        connection_id: ConnectionId,
        result: Result<(), String>,
    },
    CredentialLoaded {
        req_id: RequestId,
        connection_id: ConnectionId,
        result: Result<Option<String>, String>,
    },
    StagedChangesCommitted {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        result: Result<TransactionOutcome, DbError>,
        logs: Vec<ExecutedSql>,
    },
    QueryResultRefreshed {
        session_id: SessionId,
        tab_id: TabId,
        result_idx: usize,
        req_id: RequestId,
        result: Result<QueryStatementResult, DbError>,
        logs: Vec<ExecutedSql>,
    },
    ExplainCompleted {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        result: Result<Box<ExplainPlan>, DbError>,
        logs: Vec<ExecutedSql>,
    },
    FkPeekLoaded {
        session_id: SessionId,
        tab_id: TabId,
        req_id: RequestId,
        result: Result<FkPeekRow, DbError>,
        logs: Vec<ExecutedSql>,
    },
    SettingsSaved {
        req_id: RequestId,
        result: Result<(), String>,
    },
    WorkspaceStateSaved {
        req_id: RequestId,
        connection_id: ConnectionId,
        connection_name: String,
        session_id: SessionId,
        result: Result<(), String>,
    },
    ExportCompleted {
        req_id: RequestId,
        path: PathBuf,
        row_count: usize,
        result: Result<(), String>,
    },
}

pub trait CredentialBackend: Send + Sync {
    fn read(&self, service: &str) -> Result<Option<String>, String>;
    fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, service: &str) -> Result<(), String>;
}

fn read_credentials_utf8(store: &Credentials, service: &str) -> Result<Option<String>, String> {
    let cred = store.read(service).map_err(|err| err.to_string())?;
    let Some(cred) = cred else {
        return Ok(None);
    };
    String::from_utf8(cred.secret().to_vec())
        .map(Some)
        .map_err(|_| "stored credential is not valid UTF-8".to_owned())
}

struct SystemCredentialBackend;

impl CredentialBackend for SystemCredentialBackend {
    fn read(&self, service: &str) -> Result<Option<String>, String> {
        read_credentials_utf8(&Credentials::system(), service)
    }

    fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        Credentials::system()
            .write(service, account, secret.as_bytes())
            .map_err(|err| err.to_string())
    }

    fn delete(&self, service: &str) -> Result<(), String> {
        Credentials::system()
            .delete(service)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

struct MemoryCredentialBackend(Credentials);

impl MemoryCredentialBackend {
    fn new() -> Self {
        Self(Credentials::memory())
    }
}

impl CredentialBackend for MemoryCredentialBackend {
    fn read(&self, service: &str) -> Result<Option<String>, String> {
        read_credentials_utf8(&self.0, service)
    }

    fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.0
            .write(service, account, secret.as_bytes())
            .map_err(|err| err.to_string())
    }

    fn delete(&self, service: &str) -> Result<(), String> {
        self.0
            .delete(service)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

enum CredentialTask {
    Read {
        service: String,
        reply: tokio::sync::oneshot::Sender<Result<Option<String>, String>>,
    },
    Write {
        service: String,
        account: String,
        secret: String,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Delete {
        service: String,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
}

enum PendingCredentialRx {
    Read(tokio::sync::oneshot::Receiver<Result<Option<String>, String>>),
    Mutate(tokio::sync::oneshot::Receiver<Result<(), String>>),
}

#[derive(Clone)]
struct CredentialRunner {
    backend: Arc<dyn CredentialBackend>,
    queues: Arc<std::sync::Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<CredentialTask>>>>,
}

impl CredentialRunner {
    fn new(backend: Arc<dyn CredentialBackend>) -> Self {
        Self {
            backend,
            queues: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    fn enqueue_task(&self, service: &str, mut task: CredentialTask) {
        let Ok(mut map) = self.queues.lock() else {
            return;
        };
        if let Some(tx) = map.get(service) {
            match tx.send(task) {
                Ok(()) => return,
                Err(tokio::sync::mpsc::error::SendError(unsent)) => {
                    task = unsent;
                }
            }
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CredentialTask>();
        drop(tx.send(task));
        map.insert(service.to_owned(), tx);
        let backend = Arc::clone(&self.backend);
        let queues = Arc::clone(&self.queues);
        let service_key = service.to_owned();
        tokio::spawn(async move {
            loop {
                let next_task = {
                    let Ok(mut guard) = queues.lock() else {
                        break;
                    };
                    if let Ok(t) = rx.try_recv() {
                        t
                    } else {
                        guard.remove(&service_key);
                        drop(rx);
                        break;
                    }
                };
                let backend_ref = Arc::clone(&backend);
                match next_task {
                    CredentialTask::Read { service, reply } => {
                        let res = tokio::task::spawn_blocking(move || {
                            match backend_ref.read(&service) {
                                Ok(None) => {
                                    if let Some(legacy) = tb_core::legacy_credential_service_for(&service) {
                                        backend_ref.read(&legacy)
                                    } else {
                                        Ok(None)
                                    }
                                }
                                other => other,
                            }
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("credential read task panicked: {e}")));
                        drop(reply.send(res));
                    }
                    CredentialTask::Write {
                        service,
                        account,
                        secret,
                        reply,
                    } => {
                        let res = tokio::task::spawn_blocking(move || {
                            backend_ref.write(&service, &account, &secret)?;
                            if let Some(legacy) = tb_core::legacy_credential_service_for(&service) {
                                drop(backend_ref.delete(&legacy));
                            }
                            Ok(())
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("credential write task panicked: {e}")));
                        drop(reply.send(res));
                    }
                    CredentialTask::Delete { service, reply } => {
                        let res = tokio::task::spawn_blocking(move || {
                            backend_ref.delete(&service)?;
                            if let Some(legacy) = tb_core::legacy_credential_service_for(&service) {
                                backend_ref.delete(&legacy)?;
                            }
                            Ok(())
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("credential delete task panicked: {e}")));
                        drop(reply.send(res));
                    }
                }
            }
        });
    }

    fn password_read(&self, profile: &ConnectionProfile, explicit: &Option<String>) -> Option<PendingCredentialRx> {
        (explicit.is_none() && profile.password_mode == PasswordMode::Keychain)
            .then(|| PendingCredentialRx::Read(self.enqueue_read(&profile.credential_service())))
    }

    fn enqueue_read(
        &self,
        service: &str,
    ) -> tokio::sync::oneshot::Receiver<Result<Option<String>, String>> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.enqueue_task(
            service,
            CredentialTask::Read {
                service: service.to_owned(),
                reply,
            },
        );
        rx
    }

    fn enqueue_write(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.enqueue_task(
            service,
            CredentialTask::Write {
                service: service.to_owned(),
                account: account.to_owned(),
                secret: secret.to_owned(),
                reply,
            },
        );
        rx
    }

    fn enqueue_delete(&self, service: &str) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.enqueue_task(
            service,
            CredentialTask::Delete {
                service: service.to_owned(),
                reply,
            },
        );
        rx
    }
}

enum PathTask {
    Run(Box<dyn FnOnce() + Send + 'static>),
    Barrier(tokio::sync::oneshot::Sender<()>),
}

#[derive(Clone, Default)]
struct PathTaskRunner {
    queues: Arc<std::sync::Mutex<HashMap<PathBuf, tokio::sync::mpsc::UnboundedSender<PathTask>>>>,
}

impl PathTaskRunner {
    fn enqueue(&self, path: PathBuf, task: impl FnOnce() + Send + 'static) {
        let mut boxed = PathTask::Run(Box::new(task));
        let Ok(mut map) = self.queues.lock() else {
            return;
        };
        if let Some(tx) = map.get(&path) {
            match tx.send(boxed) {
                Ok(()) => return,
                Err(tokio::sync::mpsc::error::SendError(unsent)) => {
                    boxed = unsent;
                }
            }
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathTask>();
        drop(tx.send(boxed));
        map.insert(path.clone(), tx);
        let queues = Arc::clone(&self.queues);
        tokio::spawn(async move {
            loop {
                let next_task = {
                    let Ok(mut guard) = queues.lock() else {
                        break;
                    };
                    if let Ok(t) = rx.try_recv() {
                        t
                    } else {
                        guard.remove(&path);
                        drop(rx);
                        break;
                    }
                };
                match next_task {
                    PathTask::Run(f) => {
                        drop(tokio::task::spawn_blocking(f).await);
                    }
                    PathTask::Barrier(reply) => {
                        let _sent = reply.send(());
                    }
                }
            }
        });
    }

    fn enqueue_barriers(&self) -> Vec<tokio::sync::oneshot::Receiver<()>> {
        let Ok(map) = self.queues.lock() else {
            return Vec::new();
        };
        let mut waiters = Vec::with_capacity(map.len());
        for sender in map.values() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if sender.send(PathTask::Barrier(tx)).is_ok() {
                waiters.push(rx);
            }
        }
        waiters
    }
}

pub struct WorkerBridge {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
    event_rx: mpsc::Receiver<WorkerEvent>,
    buffered_events: std::sync::Mutex<Vec<WorkerEvent>>,
    waker: Arc<std::sync::Mutex<Option<Waker>>>,
    runtime_handle: tokio::runtime::Handle,
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl WorkerBridge {
    pub fn spawn() -> Option<Self> {
        Self::spawn_inner(
            default_session_connector(),
            false,
            Arc::new(SystemCredentialBackend),
        )
    }

    pub fn spawn_with_connector(connector: SessionConnector) -> Option<Self> {
        Self::spawn_inner(
            connector,
            true,
            Arc::new(MemoryCredentialBackend::new()),
        )
    }

    pub fn spawn_with_connector_and_credentials(
        connector: SessionConnector,
        credentials: Arc<dyn CredentialBackend>,
    ) -> Option<Self> {
        Self::spawn_inner(connector, true, credentials)
    }

    fn spawn_inner(
        connector: SessionConnector,
        in_memory_history: bool,
        credential_backend: Arc<dyn CredentialBackend>,
    ) -> Option<Self> {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel(1);
        let waker: Arc<std::sync::Mutex<Option<Waker>>> = Arc::new(std::sync::Mutex::new(None));
        let worker_waker = Arc::clone(&waker);

        let thread = std::thread::Builder::new()
            .name("tb-db-worker".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                else {
                    return;
                };
                if handle_tx.send(rt.handle().clone()).is_err() {
                    return;
                }
                rt.block_on(worker_loop(
                    cmd_rx,
                    event_tx,
                    worker_waker,
                    connector,
                    CredentialRunner::new(credential_backend),
                    in_memory_history,
                ));
            })
            .ok()?;

        let runtime_handle = handle_rx.recv().ok()?;

        Some(Self {
            cmd_tx,
            event_rx,
            buffered_events: std::sync::Mutex::new(Vec::new()),
            waker,
            runtime_handle,
            _thread: Some(thread),
        })
    }

    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime_handle.clone()
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn send(&self, cmd: WorkerCmd) {
        drop(self.cmd_tx.send(cmd));
    }

    pub(crate) fn try_send(&self, cmd: WorkerCmd) -> bool {
        self.cmd_tx.send(cmd).is_ok()
    }

    pub(crate) fn try_send_returning(&self, cmd: WorkerCmd) -> Option<WorkerCmd> {
        self.cmd_tx.send(cmd).err().map(|err| err.0)
    }

    pub fn flush_file_writes(&self) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.cmd_tx.send(WorkerCmd::FlushFileWrites { reply: tx }).is_err() {
            return false;
        }
        rx.recv().is_ok()
    }

    pub fn drain_events(&self) -> Vec<WorkerEvent> {
        let mut events = self
            .buffered_events
            .lock()
            .map(|mut buf| std::mem::take(&mut *buf))
            .unwrap_or_default();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub(crate) fn drain_persistence_events(&self) -> Vec<WorkerEvent> {
        let mut persistence = Vec::new();
        let Ok(mut buffered) = self.buffered_events.lock() else {
            return persistence;
        };
        let mut remaining = Vec::with_capacity(buffered.len());
        for ev in buffered.drain(..) {
            if matches!(
                ev,
                WorkerEvent::SettingsSaved { .. } | WorkerEvent::WorkspaceStateSaved { .. }
            ) {
                persistence.push(ev);
            } else {
                remaining.push(ev);
            }
        }
        while let Ok(ev) = self.event_rx.try_recv() {
            if matches!(
                ev,
                WorkerEvent::SettingsSaved { .. } | WorkerEvent::WorkspaceStateSaved { .. }
            ) {
                persistence.push(ev);
            } else {
                remaining.push(ev);
            }
        }
        *buffered = remaining;
        persistence
    }
}

fn emit(tx: &mpsc::Sender<WorkerEvent>, waker: &Arc<std::sync::Mutex<Option<Waker>>>, event: WorkerEvent) {
    if tx.send(event).is_ok()
        && let Ok(guard) = waker.lock()
        && let Some(w) = guard.as_ref()
    {
        w();
    }
}

async fn resolve_password_with_rx(
    profile: &ConnectionProfile,
    explicit: Option<String>,
    cred_rx: Option<PendingCredentialRx>,
) -> Result<Option<String>, String> {
    if let Some(pw) = explicit {
        return Ok((!pw.is_empty()).then_some(pw));
    }
    if profile.password_mode != PasswordMode::Keychain {
        return Ok(None);
    }
    let Some(PendingCredentialRx::Read(rx)) = cred_rx else {
        return Ok(None);
    };
    let secret = rx
        .await
        .map_err(|_| "credential worker channel closed".to_owned())??;
    Ok(secret.filter(|s| !s.is_empty()))
}

fn pick_default_schema(schemas: &[SchemaInfo], preferred: Option<&str>) -> Option<String> {
    if let Some(pref) = preferred
        && schemas.iter().any(|s| s.name == pref)
    {
        return Some(pref.to_owned());
    }
    if schemas.iter().any(|s| s.name == "public") {
        return Some("public".to_owned());
    }
    if schemas.iter().any(|s| s.name == "main") {
        return Some("main".to_owned());
    }
    schemas
        .iter()
        .find(|s| !s.is_system)
        .or_else(|| schemas.first())
        .map(|s| s.name.clone())
}

#[derive(Default)]
struct ReconnectGate {
    last_failure: Option<(Instant, DbError)>,
}

struct SessionEntry {
    connect_req_id: RequestId,
    mode_seq: u64,
    session: Arc<dyn DbSession>,
    profile: ConnectionProfile,
    password: Option<String>,
    database: Option<String>,
    reconnect_gate: Arc<tokio::sync::Mutex<ReconnectGate>>,
}

#[derive(Default)]
struct SessionSlot {
    active: Option<SessionEntry>,
    opening: Option<RequestId>,
}

type SessionMap = tokio::sync::Mutex<HashMap<SessionId, SessionSlot>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LivenessCheck {
    Fast,
    AlwaysPing,
}

enum SessionCallError {
    Operation { engine: DbEngine, error: DbError },
    Disconnected { connect_req_id: Option<RequestId>, cause: DbError },
}

struct QueryCancelEntry {
    tx: tokio::sync::watch::Sender<bool>,
    flag: Arc<std::sync::atomic::AtomicBool>,
    session: Option<Arc<dyn DbSession>>,
}
type QueryCancelMap = Arc<std::sync::Mutex<HashMap<RequestId, QueryCancelEntry>>>;
type QueryCancelHandle = (
    tokio::sync::watch::Receiver<bool>,
    Arc<std::sync::atomic::AtomicBool>,
);

struct CancelRegistration {
    map: QueryCancelMap,
    req_id: RequestId,
}

impl Drop for CancelRegistration {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.req_id);
        }
    }
}

fn supports_background_reconnect(engine: DbEngine) -> bool {
    matches!(engine, DbEngine::Postgres | DbEngine::Mysql)
}

fn unwrap_disconnect_cause(error: DbError) -> DbError {
    match error {
        DbError::DisconnectedBeforeDispatch(inner) => *inner,
        other => other,
    }
}

fn is_session_disconnect_err(session: &dyn DbSession, error: &DbError) -> bool {
    matches!(
        error,
        DbError::Disconnected | DbError::DisconnectedBeforeDispatch(_)
    ) || (session.is_disconnected()
        && matches!(
            error,
            DbError::AuthFailed(_) | DbError::ConnectionFailed(_) | DbError::TlsConfig(_)
        ))
}

fn emit_session_disconnected(
    tx: &mpsc::Sender<WorkerEvent>,
    waker: &Arc<std::sync::Mutex<Option<Waker>>>,
    session_id: SessionId,
    connect_req_id: Option<RequestId>,
    error: DbError,
) {
    if let Some(connect_req_id) = connect_req_id {
        emit(
            tx,
            waker,
            WorkerEvent::SessionDisconnected {
                session_id,
                connect_req_id,
                error: unwrap_disconnect_cause(error),
            },
        );
    }
}

async fn current_connect_req_id(
    sessions: &SessionMap,
    session_id: SessionId,
    expected_connect_req_id: RequestId,
) -> Option<RequestId> {
    let map = sessions.lock().await;
    map.get(&session_id).and_then(|slot| slot.active.as_ref())
        .filter(|entry| entry.connect_req_id == expected_connect_req_id)
        .map(|entry| entry.connect_req_id)
}

async fn emit_session_mode(
    sessions: &SessionMap,
    event_tx: &mpsc::Sender<WorkerEvent>,
    waker: &Arc<std::sync::Mutex<Option<Waker>>>,
    session_id: SessionId,
    expected_connect_req_id: Option<RequestId>,
) {
    let mut map = sessions.lock().await;
    let Some(entry) = map.get_mut(&session_id).and_then(|slot| slot.active.as_mut()) else {
        return;
    };
    if expected_connect_req_id.is_some_and(|exp| entry.connect_req_id != exp) {
        return;
    }
    entry.mode_seq = entry.mode_seq.saturating_add(1);
    let mysql_quote_mode = entry.session.mysql_quote_mode();
    let mysql_grid_quote_mode = entry.session.mysql_grid_quote_mode();
    let postgres_session_mode = entry.session.postgres_session_mode();
    emit(
        event_tx,
        waker,
        WorkerEvent::SessionModeUpdated {
            session_id,
            connect_req_id: entry.connect_req_id,
            mode_seq: entry.mode_seq,
            mysql_quote_mode,
            mysql_grid_quote_mode,
            postgres_session_mode,
        },
    );
}

async fn reconnect_session(
    sessions: &SessionMap,
    connector: &SessionConnector,
    session_id: SessionId,
    stale_session: &Arc<dyn DbSession>,
    stale_connect_req_id: RequestId,
) -> Result<(Arc<dyn DbSession>, RequestId), (Option<RequestId>, DbError)> {
    let call_started = Instant::now();
    let (gate, profile, cached_pw, database) = {
        let map = sessions.lock().await;
        let Some(entry) = map.get(&session_id).and_then(|slot| slot.active.as_ref()) else {
            return Err((None, DbError::Disconnected));
        };
        if entry.connect_req_id != stale_connect_req_id {
            return Err((None, DbError::Disconnected));
        }
        if !Arc::ptr_eq(&entry.session, stale_session) {
            return Ok((Arc::clone(&entry.session), entry.connect_req_id));
        }
        (
            Arc::clone(&entry.reconnect_gate),
            entry.profile.clone(),
            entry.password.clone(),
            entry.database.clone(),
        )
    };

    let mut gate_guard = gate.lock().await;

    {
        let map = sessions.lock().await;
        let Some(entry) = map.get(&session_id).and_then(|slot| slot.active.as_ref()) else {
            return Err((None, DbError::Disconnected));
        };
        if entry.connect_req_id != stale_connect_req_id {
            return Err((None, DbError::Disconnected));
        }
        if !Arc::ptr_eq(&entry.session, stale_session) {
            return Ok((Arc::clone(&entry.session), entry.connect_req_id));
        }
    }

    if let Some((failed_at, ref err)) = gate_guard.last_failure
        && failed_at >= call_started
    {
        let still_current = current_connect_req_id(sessions, session_id, stale_connect_req_id).await;
        return Err((still_current, err.clone()));
    }

    let pw = cached_pw;

    match (connector)(profile, pw, database).await {
        Ok((new_session, _connect_logs)) => {
            gate_guard.last_failure = None;
            let mut map = sessions.lock().await;
            let Some(entry) = map.get_mut(&session_id).and_then(|slot| slot.active.as_mut()) else {
                return Err((None, DbError::Disconnected));
            };
            if entry.connect_req_id != stale_connect_req_id {
                return Err((None, DbError::Disconnected));
            }
            entry.session = Arc::clone(&new_session);
            Ok((new_session, entry.connect_req_id))
        }
        Err(err) => {
            gate_guard.last_failure = Some((Instant::now(), err.clone()));
            let still_current = current_connect_req_id(sessions, session_id, stale_connect_req_id).await;
            Err((still_current, err))
        }
    }
}

async fn prepare_session(
    sessions: &SessionMap,
    connector: &SessionConnector,
    session_id: SessionId,
    liveness: LivenessCheck,
    expected_connect_req_id: Option<RequestId>,
) -> Result<(Arc<dyn DbSession>, RequestId), SessionCallError> {
    let (session, connect_req_id) = {
        let map = sessions.lock().await;
        let Some(entry) = map.get(&session_id).and_then(|slot| slot.active.as_ref()) else {
            return Err(SessionCallError::Disconnected {
                connect_req_id: None,
                cause: DbError::Disconnected,
            });
        };
        if expected_connect_req_id.is_some_and(|exp| entry.connect_req_id != exp) {
            return Err(SessionCallError::Disconnected {
                connect_req_id: None,
                cause: DbError::Disconnected,
            });
        }
        (Arc::clone(&entry.session), entry.connect_req_id)
    };

    if !supports_background_reconnect(session.engine()) {
        return Ok((session, connect_req_id));
    }

    if session.is_disconnected() {
        return reconnect_session(
            sessions,
            connector,
            session_id,
            &session,
            connect_req_id,
        )
        .await
        .map_err(|(cid, cause)| SessionCallError::Disconnected {
            connect_req_id: cid,
            cause,
        });
    }

    if liveness == LivenessCheck::AlwaysPing
        && let Err(err) = session.ping().await
    {
        if is_session_disconnect_err(session.as_ref(), &err) {
            return reconnect_session(
                sessions,
                connector,
                session_id,
                &session,
                connect_req_id,
            )
            .await
            .map_err(|(cid, cause)| SessionCallError::Disconnected {
                connect_req_id: cid,
                cause,
            });
        }
        return Err(SessionCallError::Operation {
            engine: session.engine(),
            error: err,
        });
    }

    Ok((session, connect_req_id))
}

struct Worker {
    sessions: SessionMap,
    connector: SessionConnector,
    event_tx: mpsc::Sender<WorkerEvent>,
    waker: Arc<std::sync::Mutex<Option<Waker>>>,
    active_cancels: QueryCancelMap,
    query_store: Option<Arc<QueryStore>>,
    // Keep history reads and writes ordered through publication of their UI events.
    history_events: tokio::sync::Mutex<()>,
    credentials: CredentialRunner,
    persistence: PathTaskRunner,
    exports: PathTaskRunner,
    settings_backed_up_epochs: Arc<std::sync::Mutex<HashMap<PathBuf, u64>>>,
}

enum OpenTarget {
    Connect { database: Option<String>, preferred_schema: Option<String> },
    Switch(String),
}

impl Worker {
    async fn open_session(
        &self,
        session_id: SessionId,
        req_id: RequestId,
        profile: ConnectionProfile,
        password: Result<Option<String>, String>,
        target: OpenTarget,
    ) {
        let result = async {
            let password = password.map_err(|msg| DbError::ConnectionFailed(format!("keychain read failed: {msg}")))?;
            let (database, preferred_schema) = match &target {
                OpenTarget::Connect { database, preferred_schema } => {
                    let database = database.as_deref().into_iter().chain(profile.database.as_deref())
                        .map(str::trim).find(|db| !db.is_empty()).map(str::to_owned);
                    (database, preferred_schema.as_deref())
                }
                OpenTarget::Switch(database) => (Some(database.clone()), None),
            };
            let (session, mut logs) = (self.connector)(profile.clone(), password.clone(), database.clone()).await?;
            let server_info = session.server_info().clone();
            let active_database = if profile.engine.supports_multi_database() {
                database.clone()
            } else {
                Some(server_info.current_database.clone())
            };
            let reconnect_db = database.or_else(|| {
                let cur = server_info.current_database.trim();
                (!cur.is_empty()).then(|| cur.to_owned())
            });
            let (databases, log) = session.list_databases().await?;
            logs.push(log);
            let (schemas, active_schema, objects) = if active_database.is_some() {
                let (schemas, log) = session.list_schemas().await?;
                logs.push(log);
                let chosen = pick_default_schema(&schemas, preferred_schema);
                let objects = if let Some(schema) = &chosen {
                    let (objects, log) = session.list_objects(schema).await?;
                    logs.push(log);
                    objects
                } else {
                    Vec::new()
                };
                (schemas, chosen, objects)
            } else {
                (Vec::new(), None, Vec::new())
            };
            let mysql_quote_mode = session.mysql_quote_mode();
            let mysql_grid_quote_mode = session.mysql_grid_quote_mode();
            let postgres_session_mode = session.postgres_session_mode();
            let event = match &target {
                OpenTarget::Connect { .. } => WorkerEvent::Connected {
                    session_id, req_id, server_info, mysql_quote_mode, mysql_grid_quote_mode,
                    postgres_session_mode, databases, active_database, schemas, active_schema, objects, logs,
                },
                OpenTarget::Switch(database) => WorkerEvent::SchemasAndObjectsLoaded {
                    session_id, req_id, is_db_switch: true, server_version: Some(server_info.version),
                    mysql_quote_mode, mysql_grid_quote_mode, postgres_session_mode, databases,
                    active_database: database.clone(), schemas, active_schema, objects, logs,
                },
            };
            let entry = SessionEntry {
                connect_req_id: req_id,
                mode_seq: 0,
                session,
                profile,
                password,
                database: reconnect_db,
                reconnect_gate: Arc::default(),
            };
            Ok((entry, event))
        }.await;

        // Only the latest open may publish. Failed switches leave the old connection usable.
        let mut sessions = self.sessions.lock().await;
        let Some(slot) = sessions.get_mut(&session_id).filter(|slot| slot.opening == Some(req_id)) else {
            return;
        };
        slot.opening = None;
        let event = match result {
            Ok((entry, event)) => {
                slot.active = Some(entry);
                event
            }
            Err(error) => {
                if slot.active.is_none() {
                    sessions.remove(&session_id);
                }
                match target {
                    OpenTarget::Connect { .. } => WorkerEvent::ConnectFailed { session_id, req_id, error },
                    OpenTarget::Switch(_) => WorkerEvent::OperationFailed { session_id, req_id, error },
                }
            }
        };
        emit(&self.event_tx, &self.waker, event);
    }
}

async fn session_safety_context(
    sessions: &SessionMap,
    session_id: SessionId,
    expected_connect_req_id: RequestId,
) -> Option<(SafetyPolicy, EnvTag, DbEngine)> {
    let map = sessions.lock().await;
    let entry = map.get(&session_id).and_then(|slot| slot.active.as_ref())?;
    (entry.connect_req_id == expected_connect_req_id)
        .then_some((entry.profile.safety, entry.profile.env, entry.profile.engine))
}

async fn run_with_reconnect<T, F, Fut>(
    ctx: &Worker,
    session_id: SessionId,
    liveness: LivenessCheck,
    allow_retry_on_disconnect: bool,
    expected_connect_req_id: Option<RequestId>,
    mut op: F,
) -> Result<T, SessionCallError>
where
    F: FnMut(Arc<dyn DbSession>) -> Fut,
    Fut: std::future::Future<Output = Result<T, DbError>>,
{
    let Worker {
        sessions,
        connector,
        event_tx,
        waker,
        ..
    } = ctx;
    let (mut session, mut connect_req_id) = match prepare_session(
        sessions,
        connector,
        session_id,
        liveness,
        expected_connect_req_id,
    )
    .await
    {
        Ok(ok) => ok,
        Err(err @ SessionCallError::Operation { .. }) => {
            emit_session_mode(sessions, event_tx, waker, session_id, expected_connect_req_id).await;
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    let mut retried = false;
    loop {
        let result = op(Arc::clone(&session)).await;
        let error = match result {
            Err(error) if is_session_disconnect_err(session.as_ref(), &error) => error,
            other => {
                emit_session_mode(sessions, event_tx, waker, session_id, Some(connect_req_id)).await;
                return other.map_err(|error| SessionCallError::Operation { engine: session.engine(), error });
            }
        };
        let safe_to_retry = allow_retry_on_disconnect || matches!(error, DbError::DisconnectedBeforeDispatch(_));
        if retried || !safe_to_retry || !supports_background_reconnect(session.engine()) {
            return Err(SessionCallError::Disconnected {
                connect_req_id: current_connect_req_id(sessions, session_id, connect_req_id).await,
                cause: unwrap_disconnect_cause(error),
            });
        }
        retried = true;
        (session, connect_req_id) = reconnect_session(sessions, connector, session_id, &session, connect_req_id)
            .await
            .map_err(|(connect_req_id, cause)| SessionCallError::Disconnected { connect_req_id, cause })?;
    }
}

async fn worker_loop(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    event_tx: mpsc::Sender<WorkerEvent>,
    waker: Arc<std::sync::Mutex<Option<Waker>>>,
    connector: SessionConnector,
    credentials: CredentialRunner,
    in_memory_history: bool,
) {
    let query_store: Option<Arc<QueryStore>> = if in_memory_history {
        QueryStore::open_in_memory().ok().map(Arc::new)
    } else {
        QueryStore::open_default().ok().map(Arc::new)
    };

    let worker = Arc::new(Worker {
        sessions: SessionMap::default(),
        active_cancels: QueryCancelMap::default(),
        connector,
        event_tx,
        waker,
        query_store,
        history_events: Default::default(),
        credentials,
        persistence: PathTaskRunner::default(),
        exports: PathTaskRunner::default(),
        settings_backed_up_epochs: Arc::new(std::sync::Mutex::new(HashMap::new())),
    });
    let mut library_task = None;
    while let Some(cmd) = cmd_rx.recv().await {
        let worker = Arc::clone(&worker);
        let credentials = &worker.credentials;
        let active_cancels = &worker.active_cancels;
        // Register ownership in command order, before any asynchronous connection work.
        let mut select_db_existing = None;
        match &cmd {
            WorkerCmd::Connect { session_id, req_id, .. } => {
                worker.sessions.lock().await.entry(*session_id).or_default().opening = Some(*req_id);
            }
            WorkerCmd::SelectDatabase { session_id, req_id, .. } => {
                let mut map = worker.sessions.lock().await;
                let slot = map.entry(*session_id).or_default();
                slot.opening = Some(*req_id);
                select_db_existing = slot
                    .active
                    .as_ref()
                    .map(|e| (e.profile.clone(), e.password.clone()));
            }
            WorkerCmd::Disconnect { session_id } => {
                worker.sessions.lock().await.remove(session_id);
                continue;
            }
            WorkerCmd::SaveSettings { .. }
            | WorkerCmd::SaveWorkspaceState { .. }
            | WorkerCmd::DeleteWorkspaceState { .. }
            | WorkerCmd::FlushFileWrites { .. }
            | WorkerCmd::ExportRows { .. } => {
                match cmd {
                    WorkerCmd::SaveSettings {
                        req_id,
                        path,
                        settings,
                        backup_epoch,
                    } => {
                        let epochs = Arc::clone(&worker.settings_backed_up_epochs);
                        let event_tx = worker.event_tx.clone();
                        let waker = Arc::clone(&worker.waker);
                        worker.persistence.enqueue(path.clone(), move || {
                            let should_backup = backup_epoch.is_some_and(|epoch| {
                                epochs
                                    .lock()
                                    .ok()
                                    .is_none_or(|map| map.get(&path).copied() != Some(epoch))
                            });
                            let res = if should_backup {
                                let backed_up = SettingsStore::at(path.clone())
                                    .backup_and_save(&settings)
                                    .map(|_| ());
                                if backed_up.is_ok()
                                    && let Some(epoch) = backup_epoch
                                    && let Ok(mut map) = epochs.lock()
                                {
                                    map.insert(path, epoch);
                                }
                                backed_up
                            } else {
                                SettingsStore::at(path).save(&settings)
                            };
                            emit(
                                &event_tx,
                                &waker,
                                WorkerEvent::SettingsSaved {
                                    req_id,
                                    result: res.map_err(|e| e.to_string()),
                                },
                            );
                        });
                    }
                    WorkerCmd::SaveWorkspaceState {
                        req_id,
                        dir,
                        connection_id,
                        connection_name,
                        session_id,
                        state,
                    } => {
                        let store = WorkspaceStateStore::at(dir);
                        let key = store.path_for(connection_id);
                        let event_tx = worker.event_tx.clone();
                        let waker = Arc::clone(&worker.waker);
                        worker.persistence.enqueue(key, move || {
                            let res = store.save(connection_id, &state);
                            emit(
                                &event_tx,
                                &waker,
                                WorkerEvent::WorkspaceStateSaved {
                                    req_id,
                                    connection_id,
                                    connection_name,
                                    session_id,
                                    result: res.map_err(|e| e.to_string()),
                                },
                            );
                        });
                    }
                    WorkerCmd::DeleteWorkspaceState { dir, connection_id } => {
                        let store = WorkspaceStateStore::at(dir);
                        let key = store.path_for(connection_id);
                        worker.persistence.enqueue(key, move || {
                            drop(store.delete(connection_id));
                        });
                    }
                    WorkerCmd::FlushFileWrites { reply } => {
                        let mut waiters = worker.persistence.enqueue_barriers();
                        waiters.extend(worker.exports.enqueue_barriers());
                        tokio::spawn(async move {
                            for rx in waiters {
                                drop(rx.await);
                            }
                            let _sent = reply.send(());
                        });
                    }
                    WorkerCmd::ExportRows {
                        req_id,
                        path,
                        engine,
                        format,
                        schema,
                        table_name,
                        columns,
                        rows,
                    } => {
                        let event_tx = worker.event_tx.clone();
                        let waker = Arc::clone(&worker.waker);
                        worker.exports.enqueue(path.clone(), move || {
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
                            emit(
                                &event_tx,
                                &waker,
                                WorkerEvent::ExportCompleted {
                                    req_id,
                                    path,
                                    row_count,
                                    result,
                                },
                            );
                        });
                    }
                    _ => unreachable!(),
                }
                continue;
            }
            _ => {}
        }

        let cred_rx = match &cmd {
            WorkerCmd::SaveCredential {
                service,
                account,
                secret,
                ..
            } => Some(PendingCredentialRx::Mutate(if secret.is_empty() {
                credentials.enqueue_delete(service)
            } else {
                credentials.enqueue_write(service, account, secret)
            })),
            WorkerCmd::DeleteCredential { service, .. } => {
                Some(PendingCredentialRx::Mutate(credentials.enqueue_delete(service)))
            }
            WorkerCmd::LoadCredentialForEdit { service, .. } => {
                Some(PendingCredentialRx::Read(credentials.enqueue_read(service)))
            }
            WorkerCmd::Connect { profile, prompt_password, .. }
            | WorkerCmd::TestConnection { profile, password_override: prompt_password, .. } => {
                credentials.password_read(profile, prompt_password)
            }
            WorkerCmd::SelectDatabase { profile, prompt_password, .. }
                if select_db_existing.is_none() =>
            {
                credentials.password_read(profile, prompt_password)
            }
            _ => None,
        };

        let (cancel_handle, cancel_target_session) = match &cmd {
            WorkerCmd::ExecuteSql { req_id, .. } => {
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                if let Ok(mut guard) = active_cancels.lock() {
                    guard.insert(
                        *req_id,
                        QueryCancelEntry {
                            tx: cancel_tx,
                            flag: Arc::clone(&cancel_flag),
                            session: None,
                        },
                    );
                }
                (Some((cancel_rx, cancel_flag)), None)
            }
            WorkerCmd::CancelQuery { req_id, .. } => {
                let target = if let Ok(guard) = active_cancels.lock()
                    && let Some(entry) = guard.get(req_id)
                {
                    entry.flag.store(true, std::sync::atomic::Ordering::Release);
                    entry.tx.send_replace(true);
                    entry.session.clone()
                } else {
                    None
                };
                (None, target)
            }
            _ => (None, None),
        };

        // Publish library snapshots in order so a late load or save cannot undo a deletion.
        let library = matches!(cmd, WorkerCmd::LoadQueryLibrary { .. } | WorkerCmd::SaveQuery { .. }
            | WorkerCmd::DeleteFromLibrary(_));
        let previous = if library { library_task.take() } else { None };
        let task = tokio::spawn(async move {
            if let Some(previous) = previous {
                drop(previous.await);
            }
            handle_cmd(&worker, cmd, cancel_handle, cancel_target_session, cred_rx, select_db_existing).await;
        });
        if library {
            library_task = Some(task);
        }
    }
}

async fn handle_cmd(
    worker_ctx: &Worker,
    cmd: WorkerCmd,
    cancel_handle: Option<QueryCancelHandle>,
    cancel_target_session: Option<Arc<dyn DbSession>>,
    cred_rx: Option<PendingCredentialRx>,
    select_db_existing: Option<(ConnectionProfile, Option<String>)>,
) {
    let Worker { sessions, connector, event_tx, waker, active_cancels, query_store, history_events, .. } = worker_ctx;
    match cmd {
        WorkerCmd::Connect { session_id, req_id, profile, prompt_password, database, preferred_schema } => {
            let password = resolve_password_with_rx(&profile, prompt_password, cred_rx).await;
            worker_ctx.open_session(
                session_id, req_id, profile, password, OpenTarget::Connect { database, preferred_schema },
            ).await;
        }

        WorkerCmd::UpdateSessionMetadata {
            session_id,
            name,
            folder,
            color,
        } => {
            let mut map = sessions.lock().await;
            if let Some(entry) = map.get_mut(&session_id).and_then(|slot| slot.active.as_mut()) {
                entry.profile.name = name;
                entry.profile.folder = folder;
                entry.profile.color = color;
            }
        }

        WorkerCmd::SelectDatabase {
            session_id,
            req_id,
            profile,
            prompt_password,
            database,
        } => {
            let (target_profile, pw) = if let Some((bound_profile, bound_pw)) = select_db_existing {
                let resolved_pw = match prompt_password {
                    Some(pw) => (!pw.is_empty()).then_some(pw),
                    None => bound_pw,
                };
                (bound_profile, Ok(resolved_pw))
            } else {
                let resolved = resolve_password_with_rx(&profile, prompt_password, cred_rx).await;
                (profile, resolved)
            };
            worker_ctx.open_session(session_id, req_id, target_profile, pw, OpenTarget::Switch(database)).await;
        }

        WorkerCmd::SelectSchema {
            session_id,
            req_id,
            connect_req_id,
            schema,
        } => {
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                LivenessCheck::Fast,
                true,
                Some(connect_req_id),
                |session| {
                    let schema = schema.clone();
                    async move { session.list_objects(&schema).await }
                },
            )
            .await;

            match outcome {
                Ok((objects, log)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::ObjectsLoaded {
                        session_id,
                        req_id,
                        schema,
                        objects,
                        logs: vec![log],
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::OperationFailed {
                            session_id,
                            req_id,
                            error: DbError::Disconnected,
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::OperationFailed { session_id, req_id, error },
                ),
            }
        }

        WorkerCmd::LoadColumns {
            session_id,
            req_id,
            connect_req_id,
            schema,
            object,
        } => {
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                LivenessCheck::Fast,
                true,
                Some(connect_req_id),
                |session| {
                    let schema = schema.clone();
                    let object = object.clone();
                    async move { session.list_columns(&schema, &object).await }
                },
            )
            .await;

            match outcome {
                Ok((columns, log)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::ColumnsLoaded {
                        session_id,
                        req_id,
                        schema,
                        object,
                        columns: Ok(columns),
                        logs: vec![log],
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::ColumnsLoaded {
                            session_id,
                            req_id,
                            schema,
                            object,
                            columns: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::ColumnsLoaded {
                        session_id,
                        req_id,
                        schema,
                        object,
                        columns: Err(error),
                        logs: Vec::new(),
                    },
                ),
            }
        }

        WorkerCmd::ReloadWorkspace {
            session_id,
            req_id,
            connect_req_id,
            active_schema,
        } => {
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                LivenessCheck::Fast,
                true,
                Some(connect_req_id),
                |session| {
                    let active_schema = active_schema.clone();
                    async move {
                        let mut logs = Vec::new();
                        let (databases, db_log) = session.list_databases().await?;
                        logs.push(db_log);
                        let (schemas, schema_log) = session.list_schemas().await?;
                        logs.push(schema_log);
                        let chosen = pick_default_schema(&schemas, active_schema.as_deref());
                        let objects = if let Some(ref schema_name) = chosen {
                            let (objs, obj_log) = session.list_objects(schema_name).await?;
                            logs.push(obj_log);
                            objs
                        } else {
                            Vec::new()
                        };
                        let active_database = session.server_info().current_database.clone();
                        Ok((
                            databases,
                            active_database,
                            schemas,
                            chosen,
                            objects,
                            logs,
                        ))
                    }
                },
            )
            .await;

            match outcome {
                Ok((
                    databases,
                    active_database,
                    schemas,
                    chosen,
                    objects,
                    logs,
                )) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::SchemasAndObjectsLoaded {
                        session_id,
                        req_id,
                        is_db_switch: false,
                        server_version: None,
                        mysql_quote_mode: None,
                        mysql_grid_quote_mode: None,
                        postgres_session_mode: None,
                        databases,
                        active_database,
                        schemas,
                        active_schema: chosen,
                        objects,
                        logs,
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::OperationFailed {
                            session_id,
                            req_id,
                            error: DbError::Disconnected,
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::OperationFailed { session_id, req_id, error },
                ),
            }
        }

        WorkerCmd::FetchTablePage {
            session_id,
            tab_id,
            req_id,
            connect_req_id,
            request,
        } => {
            let has_custom_filter = request
                .filter_where
                .as_deref()
                .is_some_and(|w| !w.trim().is_empty());
            let liveness = if has_custom_filter {
                LivenessCheck::AlwaysPing
            } else {
                LivenessCheck::Fast
            };
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                liveness,
                !has_custom_filter,
                Some(connect_req_id),
                |session| {
                    let req = request.clone();
                    async move { session.fetch_table_page(&req).await }
                },
            )
            .await;

            match outcome {
                Ok((page, logs)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::TablePageLoaded {
                        session_id,
                        tab_id,
                        req_id,
                        result: Ok(page),
                        logs,
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::TablePageLoaded {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { mut error, .. }) => {
                    let logs = match &mut error {
                        DbError::QueryFailed { statement, .. } => statement.take().map(|log| *log).into_iter().collect(),
                        _ => Vec::new(),
                    };
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::TablePageLoaded {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(error),
                            logs,
                        },
                    );
                }
            }
        }

        WorkerCmd::DescribeTable {
            session_id,
            tab_id,
            req_id,
            connect_req_id,
            schema,
            table,
        } => {
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                LivenessCheck::Fast,
                true,
                Some(connect_req_id),
                |session| {
                    let schema = schema.clone();
                    let table = table.clone();
                    async move { session.describe_table(&schema, &table).await }
                },
            )
            .await;

            match outcome {
                Ok((structure, logs)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::TableStructureLoaded {
                        session_id,
                        tab_id,
                        req_id,
                        result: Ok(structure),
                        logs,
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::TableStructureLoaded {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::TableStructureLoaded {
                        session_id,
                        tab_id,
                        req_id,
                        result: Err(error),
                        logs: Vec::new(),
                    },
                ),
            }
        }

        WorkerCmd::ExecuteSql {
            session_id,
            tab_id,
            req_id,
            engine,
            connect_req_id,
            connection_id,
            connection_name,
            database,
            statements,
            executed_sql_text,
            row_limit,
            record_history,
            expected_sql_mode,
        } => {
            let Some((mut cancel_rx, cancel_flag)) = cancel_handle else {
                return;
            };
            let _cancel_guard = CancelRegistration {
                map: Arc::clone(active_cancels),
                req_id,
            };

            let start = Instant::now();
            let mut ticker = tokio::time::interval(Duration::from_millis(100));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;

            let initial_sql_mode = SqlSessionMode {
                mysql: if engine == DbEngine::Mysql {
                    expected_sql_mode.mysql
                } else {
                    None
                },
                postgres: if engine == DbEngine::Postgres {
                    expected_sql_mode.postgres.clone()
                } else {
                    None
                },
            };
            let mut skipped_for_mode_mismatch = false;
            let safety_block = if let Some((SafetyPolicy::ReadOnly, env, session_engine)) =
                session_safety_context(sessions, session_id, connect_req_id).await
            {
                match evaluate_sql_safety_for_engine_with_session_mode(
                    session_engine,
                    SafetyPolicy::ReadOnly,
                    env,
                    &statements,
                    initial_sql_mode.clone(),
                ) {
                    SafetyDecision::Block { reason, .. } => Some((session_engine, reason)),
                    _ => None,
                }
            } else {
                None
            };
            let outcome = if let Some((blocked_engine, reason)) = safety_block {
                Err(SessionCallError::Operation {
                    engine: blocked_engine,
                    error: DbError::InvalidInput(reason),
                })
            } else if cancel_flag.load(std::sync::atomic::Ordering::Acquire) || *cancel_rx.borrow() {
                Err(SessionCallError::Operation {
                    engine: DbEngine::Postgres,
                    error: DbError::Cancelled,
                })
            } else {
                let prep_fut = prepare_session(
                    sessions,
                    connector,
                    session_id,
                    LivenessCheck::AlwaysPing,
                    Some(connect_req_id),
                );
                tokio::pin!(prep_fut);

                let prepared = loop {
                    tokio::select! {
                        res = &mut prep_fut => break Some(res),
                        Ok(()) = cancel_rx.changed() => {
                            if *cancel_rx.borrow() {
                                break None;
                            }
                        }
                        _ = ticker.tick() => {
                            emit(
                                event_tx,
                                waker,
                                WorkerEvent::QueryTick {
                                    session_id,
                                    tab_id,
                                    req_id,
                                    elapsed_ms: start.elapsed().as_millis() as u64,
                                },
                            );
                        }
                    }
                };

                match prepared {
                    None => Err(SessionCallError::Operation {
                        engine: DbEngine::Postgres,
                        error: DbError::Cancelled,
                    }),
                    Some(Err(err)) => Err(err),
                    Some(Ok((mut session, mut session_cid))) => {
                        let cancel_key = req_id.get();
                        let mut retried_pre_dispatch = false;
                        loop {
                            let pre_cancelled = if let Ok(mut guard) = active_cancels.lock() {
                                match guard.get_mut(&req_id) {
                                    Some(entry) if !entry.flag.load(std::sync::atomic::Ordering::Acquire) => {
                                        entry.session = Some(Arc::clone(&session));
                                        false
                                    }
                                    _ => true,
                                }
                            } else {
                                cancel_flag.load(std::sync::atomic::Ordering::Acquire) || *cancel_rx.borrow()
                            };
                            if pre_cancelled || *cancel_rx.borrow() {
                                break Err(SessionCallError::Operation {
                                    engine: session.engine(),
                                    error: DbError::Cancelled,
                                });
                            }
                            let exec_res = {
                                let exec_fut = session.execute_sql_cancellable_checked(
                                    &statements,
                                    row_limit,
                                    cancel_key,
                                    Some(cancel_flag.as_ref()),
                                    expected_sql_mode.clone(),
                                );
                                tokio::pin!(exec_fut);
                                loop {
                                    tokio::select! {
                                        res = &mut exec_fut => break res,
                                        _ = ticker.tick() => {
                                            emit(
                                                event_tx,
                                                waker,
                                                WorkerEvent::QueryTick {
                                                    session_id,
                                                    tab_id,
                                                    req_id,
                                                    elapsed_ms: start.elapsed().as_millis() as u64,
                                                },
                                            );
                                        }
                                    }
                                }
                            };
                            match exec_res {
                                Ok((batch, logs)) => {
                                    break Ok((batch, logs, session_cid));
                                }
                                Err(err @ (DbError::MysqlModeMismatch | DbError::PostgresStringModeMismatch)) => {
                                    skipped_for_mode_mismatch = true;
                                    break Err(SessionCallError::Operation {
                                        engine: session.engine(),
                                        error: err,
                                    });
                                }
                                Err(DbError::DisconnectedBeforeDispatch(cause)) => {
                                    if cancel_flag.load(std::sync::atomic::Ordering::Acquire) || *cancel_rx.borrow() {
                                        break Err(SessionCallError::Operation {
                                            engine: session.engine(),
                                            error: DbError::Cancelled,
                                        });
                                    }
                                    if retried_pre_dispatch || !supports_background_reconnect(session.engine()) {
                                        let cid = current_connect_req_id(sessions, session_id, session_cid).await;
                                        break Err(SessionCallError::Disconnected {
                                            connect_req_id: cid,
                                            cause: *cause,
                                        });
                                    }
                                    retried_pre_dispatch = true;
                                    if let Ok(mut guard) = active_cancels.lock()
                                        && let Some(entry) = guard.get_mut(&req_id)
                                    {
                                        entry.session = None;
                                    }
                                    let reconnected = {
                                        let rec_fut = reconnect_session(
                                            sessions,
                                            connector,
                                            session_id,
                                            &session,
                                            session_cid,
                                        );
                                        tokio::pin!(rec_fut);
                                        loop {
                                            tokio::select! {
                                                res = &mut rec_fut => break Some(res),
                                                Ok(()) = cancel_rx.changed() => {
                                                    if *cancel_rx.borrow() {
                                                        break None;
                                                    }
                                                }
                                                _ = ticker.tick() => {
                                                    emit(
                                                        event_tx,
                                                        waker,
                                                        WorkerEvent::QueryTick {
                                                            session_id,
                                                            tab_id,
                                                            req_id,
                                                            elapsed_ms: start.elapsed().as_millis() as u64,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                    };
                                    match reconnected {
                                        None => {
                                            break Err(SessionCallError::Operation {
                                                engine: session.engine(),
                                                error: DbError::Cancelled,
                                            });
                                        }
                                        Some(Err((cid, cause))) => {
                                            break Err(SessionCallError::Disconnected {
                                                connect_req_id: cid,
                                                cause,
                                            });
                                        }
                                        Some(Ok((fresh_session, fresh_cid))) => {
                                            session = fresh_session;
                                            session_cid = fresh_cid;
                                        }
                                    }
                                }
                                Err(error) if is_session_disconnect_err(session.as_ref(), &error) => {
                                    let cid = current_connect_req_id(sessions, session_id, session_cid).await;
                                    break Err(SessionCallError::Disconnected {
                                        connect_req_id: cid,
                                        cause: unwrap_disconnect_cause(error),
                                    });
                                }
                                Err(error) => {
                                    break Err(SessionCallError::Operation {
                                        engine: session.engine(),
                                        error,
                                    });
                                }
                            }
                        }
                    }
                }
            };

            let (result, logs) = match outcome {
                Ok((batch, logs, cid)) => {
                    emit_session_mode(sessions, event_tx, waker, session_id, Some(cid)).await;
                    (Ok(batch), logs)
                }
                Err(SessionCallError::Disconnected { connect_req_id: cid, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, cid, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::QueryCompleted {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                            recorded_history: None,
                        },
                    );
                    return;
                }
                Err(SessionCallError::Operation { error, .. }) => {
                    emit_session_mode(
                        sessions,
                        event_tx,
                        waker,
                        session_id,
                        Some(connect_req_id),
                    )
                    .await;
                    (Err(error), Vec::new())
                }
            };

            let has_credentials = batch_sets_credentials_with_session_mode(
                engine,
                &statements,
                &executed_sql_text,
                initial_sql_mode,
            );
            let _publication;
            let recorded_history = if !skipped_for_mode_mismatch
                && record_history
                && !has_credentials
                && let Some(store) = query_store.clone()
                && !trim_sql_whitespace_for_engine(engine, &executed_sql_text).is_empty()
            {
                let (duration_ms, rows_count, error) = match &result {
                    Ok(batch) => {
                        let err = if batch.cancelled {
                            Some("Query cancelled".to_owned())
                        } else if batch.results.iter().any(|r| r.error.is_some()) {
                            Some(REDACTED_HISTORY_QUERY_ERROR.to_owned())
                        } else {
                            None
                        };
                        let rows = if batch.results.iter().any(|r| r.is_tabular()) {
                            Some(batch.results.iter().map(|r| r.rows.len() as u64).sum())
                        } else {
                            batch
                                .results
                                .iter()
                                .filter_map(|r| r.rows_affected)
                                .reduce(|a, b| a + b)
                        };
                        (batch.total_elapsed_ms, rows, err)
                    }
                    Err(DbError::Cancelled) => {
                        (start.elapsed().as_millis() as u64, None, Some("Query cancelled".to_owned()))
                    }
                    Err(_) => (
                        start.elapsed().as_millis() as u64,
                        None,
                        Some(REDACTED_HISTORY_QUERY_ERROR.to_owned()),
                    ),
                };
                let entry = NewHistoryEntry {
                    connection_id: Some(connection_id),
                    connection_name,
                    database_name: database,
                    sql: executed_sql_text,
                    duration_ms,
                    rows_count,
                    error,
                };
                _publication = history_events.lock().await;
                tokio::task::spawn_blocking(move || store.record_history(&entry).ok())
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };

            emit(
                event_tx,
                waker,
                WorkerEvent::QueryCompleted {
                    session_id,
                    tab_id,
                    req_id,
                    result,
                    logs,
                    recorded_history,
                },
            );
        }

        WorkerCmd::CancelQuery { req_id, .. } => {
            if let Some(session) = cancel_target_session {
                drop(session.cancel_query_by_key(req_id.get()).await);
            }
        }

        WorkerCmd::LoadQueryLibrary {
            session_id,
            connection_id,
        } => {
            let _publication = history_events.lock().await;
            let (saved_queries, saved_queries_loaded, history, history_loaded, error) =
                if let Some(store) = query_store.clone() {
                    tokio::task::spawn_blocking(move || {
                        let mut errors = Vec::new();
                        let (saved, saved_ok) = match store.list_saved_queries(Some(connection_id), None) {
                            Ok(list) => (list, true),
                            Err(e) => {
                                errors.push(format!("saved queries: {e}"));
                                (Vec::new(), false)
                            }
                        };
                        let (hist, hist_ok) = match store.list_history(Some(connection_id), None, QUERY_HISTORY_LIMIT) {
                            Ok(list) => (list, true),
                            Err(e) => {
                                errors.push(format!("query history: {e}"));
                                (Vec::new(), false)
                            }
                        };
                        let err = (!errors.is_empty())
                            .then(|| format!("Could not load {}", errors.join("; ")));
                        (saved, saved_ok, hist, hist_ok, err)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (
                            Vec::new(),
                            false,
                            Vec::new(),
                            false,
                            Some(format!("Could not load query library: {e}")),
                        )
                    })
                } else {
                    (Vec::new(), false, Vec::new(), false, None)
                };
            emit(
                event_tx,
                waker,
                WorkerEvent::QueryLibraryLoaded {
                    session_id,
                    saved_queries,
                    saved_queries_loaded,
                    history,
                    history_loaded,
                    error,
                },
            );
        }

        WorkerCmd::SaveQuery {
            session_id,
            tab_id,
            session_connection_id,
            connection_id,
            id,
            folder,
            name,
            sql,
        } => {
            let saved_query = SavedQuery {
                id: id.unwrap_or_default(),
                connection_id,
                folder,
                name,
                sql,
                updated_at: chrono::Utc::now(),
            };
            let (saved, saved_queries, saved_queries_loaded, error) = if let Some(store) = query_store.clone() {
                let query_clone = saved_query.clone();
                tokio::task::spawn_blocking(move || match store.upsert_saved_query(&query_clone) {
                    Ok(()) => match store.list_saved_queries(Some(session_connection_id), None) {
                        Ok(list) => (Some(query_clone), list, true, None),
                        Err(_) => (Some(query_clone), Vec::new(), false, None),
                    },
                    Err(e) => (None, Vec::new(), false, Some(e.to_string())),
                })
                .await
                .unwrap_or_else(|e| (None, Vec::new(), false, Some(e.to_string())))
            } else {
                (
                    None,
                    Vec::new(),
                    false,
                    Some("Local query store is unavailable".to_owned()),
                )
            };
            emit(
                event_tx,
                waker,
                WorkerEvent::SavedQueryMutated {
                    session_id,
                    tab_id,
                    saved,
                    saved_queries,
                    saved_queries_loaded,
                    error,
                },
            );
        }

        WorkerCmd::DeleteFromLibrary(target) => {
            let _publication;
            if matches!(target, LibraryDeletion::ConnectionHistory(_)) {
                _publication = history_events.lock().await;
            }
            let result = if let Some(store) = query_store.clone() {
                tokio::task::spawn_blocking(move || match target {
                    LibraryDeletion::SavedQuery(id) => store.delete_saved_query(id),
                    LibraryDeletion::ConnectionHistory(id) => store.clear_history(Some(id)),
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|result| result.map_err(|e| e.to_string()))
            } else {
                Err("Local query store is unavailable".to_owned())
            };
            emit(event_tx, waker, WorkerEvent::LibraryDeleted { target, result });
        }

        WorkerCmd::Disconnect { .. }
        | WorkerCmd::SaveSettings { .. }
        | WorkerCmd::SaveWorkspaceState { .. }
        | WorkerCmd::DeleteWorkspaceState { .. }
        | WorkerCmd::FlushFileWrites { .. }
        | WorkerCmd::ExportRows { .. } => unreachable!("handled by the dispatcher"),

        WorkerCmd::TestConnection {
            req_id,
            profile,
            password_override,
        } => {
            let result = match resolve_password_with_rx(&profile, password_override, cred_rx).await {
                Ok(pw) => test_connection(&profile, pw.as_deref()).await,
                Err(msg) => Err(DbError::ConnectionFailed(format!("keychain read failed: {msg}"))),
            };
            emit(event_tx, waker, WorkerEvent::TestResult { req_id, result });
        }

        WorkerCmd::SaveCredential {
            req_id,
            connection_id,
            ..
        } => {
            let result = match cred_rx {
                Some(PendingCredentialRx::Mutate(rx)) => rx
                    .await
                    .map_err(|_| "credential worker channel closed".to_owned())
                    .and_then(|res| res),
                _ => Ok(()),
            };
            emit(
                event_tx,
                waker,
                WorkerEvent::CredentialSaved {
                    req_id,
                    connection_id,
                    result,
                },
            );
        }

        WorkerCmd::DeleteCredential {
            req_id,
            connection_id,
            ..
        } => {
            let result = match cred_rx {
                Some(PendingCredentialRx::Mutate(rx)) => rx
                    .await
                    .map_err(|_| "credential worker channel closed".to_owned())
                    .and_then(|res| res),
                _ => Ok(()),
            };
            emit(
                event_tx,
                waker,
                WorkerEvent::CredentialDeleted {
                    req_id,
                    connection_id,
                    result,
                },
            );
        }

        WorkerCmd::LoadCredentialForEdit {
            req_id,
            connection_id,
            ..
        } => {
            let result = match cred_rx {
                Some(PendingCredentialRx::Read(rx)) => rx
                    .await
                    .map_err(|_| "credential worker channel closed".to_owned())
                    .and_then(|res| res),
                _ => Ok(None),
            };
            emit(
                event_tx,
                waker,
                WorkerEvent::CredentialLoaded {
                    req_id,
                    connection_id,
                    result,
                },
            );
        }

        WorkerCmd::CommitStagedChanges {
            session_id,
            tab_id,
            req_id,
            connect_req_id,
            batch,
        } => {
            let ro_block = session_safety_context(sessions, session_id, connect_req_id)
                .await
                .and_then(|(policy, _, engine)| {
                    (policy == SafetyPolicy::ReadOnly).then_some(engine)
                });
            let outcome = if let Some(blocked_engine) = ro_block {
                Err(SessionCallError::Operation {
                    engine: blocked_engine,
                    error: DbError::InvalidInput("Read-Only connection blocks committing staged changes".to_owned()),
                })
            } else {
                run_with_reconnect(
                    worker_ctx,
                    session_id,
                    LivenessCheck::AlwaysPing,
                    false,
                    Some(connect_req_id),
                    |session| {
                        let batch = batch.clone();
                        async move { session.execute_staged_mutations(&batch).await }
                    },
                )
                .await
            };

            match outcome {
                Ok((outcome, logs)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::StagedChangesCommitted {
                        session_id,
                        tab_id,
                        req_id,
                        result: Ok(outcome),
                        logs,
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::StagedChangesCommitted {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { engine, error }) => {
                    let sql = batch
                        .render_sql(engine)
                        .map(|s| s.join("\n"))
                        .unwrap_or_default();
                    let logs = vec![ExecutedSql {
                        sql,
                        duration_ms: 0,
                        error: Some(error.to_string()),
                    }];
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::StagedChangesCommitted {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(error),
                            logs,
                        },
                    );
                }
            }
        }

        WorkerCmd::RefreshQueryResult {
            session_id,
            tab_id,
            result_idx,
            req_id,
            connect_req_id,
            sql,
            row_limit,
            expected_sql_mode,
        } => {
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                LivenessCheck::Fast,
                false,
                Some(connect_req_id),
                |session| {
                    let stmts = vec![sql.clone()];
                    let mode = expected_sql_mode.clone();
                    async move {
                        let (batch, logs) = session
                            .execute_sql_cancellable_checked(&stmts, row_limit, req_id.get(), None, mode)
                            .await?;
                        let first = batch.results.into_iter().next().ok_or_else(|| {
                            DbError::InvalidInput("Query refresh returned no result".to_owned())
                        })?;
                        Ok((first, logs))
                    }
                },
            )
            .await;

            match outcome {
                Ok((stmt_res, logs)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::QueryResultRefreshed {
                        session_id,
                        tab_id,
                        result_idx,
                        req_id,
                        result: Ok(stmt_res),
                        logs,
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::QueryResultRefreshed {
                            session_id,
                            tab_id,
                            result_idx,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::QueryResultRefreshed {
                        session_id,
                        tab_id,
                        result_idx,
                        req_id,
                        result: Err(error),
                        logs: Vec::new(),
                    },
                ),
            }
        }

        WorkerCmd::ExplainSql {
            session_id,
            tab_id,
            req_id,
            connect_req_id,
            statement,
            analyze,
            expected_sql_mode,
        } => {
            let ro_block = if analyze
                && let Some((SafetyPolicy::ReadOnly, env, session_engine)) =
                    session_safety_context(sessions, session_id, connect_req_id).await
            {
                let wrapped = vec![build_explain_sql_for_engine(session_engine, &statement, true)];
                match evaluate_sql_safety_for_engine_with_session_mode(
                    session_engine,
                    SafetyPolicy::ReadOnly,
                    env,
                    &wrapped,
                    expected_sql_mode.clone(),
                ) {
                    SafetyDecision::Block { reason, .. } => Some((session_engine, reason)),
                    _ => None,
                }
            } else {
                None
            };
            let liveness = if analyze {
                LivenessCheck::AlwaysPing
            } else {
                LivenessCheck::Fast
            };
            let outcome = if let Some((blocked_engine, reason)) = ro_block {
                Err(SessionCallError::Operation {
                    engine: blocked_engine,
                    error: DbError::InvalidInput(reason),
                })
            } else {
                run_with_reconnect(
                    worker_ctx,
                    session_id,
                    liveness,
                    !analyze,
                    Some(connect_req_id),
                    |session| {
                        let stmt = statement.clone();
                        let expected_mode = expected_sql_mode.clone();
                        async move { session.explain_sql_checked(&stmt, analyze, expected_mode).await }
                    },
                )
                .await
            };

            match outcome {
                Ok((plan, log)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::ExplainCompleted {
                        session_id,
                        tab_id,
                        req_id,
                        result: Ok(Box::new(plan)),
                        logs: vec![log],
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id: cid, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, cid, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::ExplainCompleted {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::ExplainCompleted {
                        session_id,
                        tab_id,
                        req_id,
                        result: Err(error),
                        logs: Vec::new(),
                    },
                ),
            }
        }

        WorkerCmd::FetchFkPeek {
            session_id,
            tab_id,
            req_id,
            connect_req_id,
            fk,
            components,
        } => {
            let outcome = run_with_reconnect(
                worker_ctx,
                session_id,
                LivenessCheck::Fast,
                true,
                Some(connect_req_id),
                |session| {
                    let fk = fk.clone();
                    let components = components.clone();
                    async move { session.fetch_fk_row(&fk, &components).await }
                },
            )
            .await;

            match outcome {
                Ok((peek, log)) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::FkPeekLoaded {
                        session_id,
                        tab_id,
                        req_id,
                        result: Ok(peek),
                        logs: vec![log],
                    },
                ),
                Err(SessionCallError::Disconnected { connect_req_id, cause }) => {
                    emit_session_disconnected(event_tx, waker, session_id, connect_req_id, cause);
                    emit(
                        event_tx,
                        waker,
                        WorkerEvent::FkPeekLoaded {
                            session_id,
                            tab_id,
                            req_id,
                            result: Err(DbError::Disconnected),
                            logs: Vec::new(),
                        },
                    );
                }
                Err(SessionCallError::Operation { error, .. }) => emit(
                    event_tx,
                    waker,
                    WorkerEvent::FkPeekLoaded {
                        session_id,
                        tab_id,
                        req_id,
                        result: Err(error),
                        logs: Vec::new(),
                    },
                ),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct GatedCredBackend {
        ops: Mutex<Vec<(&'static str, String)>>,
        secrets: Mutex<HashMap<String, String>>,
        write_gate: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    }

    impl GatedCredBackend {
        fn new(gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>) -> Self {
            Self {
                ops: Mutex::new(Vec::new()),
                secrets: Mutex::new(HashMap::new()),
                write_gate: Mutex::new(gate),
            }
        }

        fn ops_for(&self, service: &str) -> Vec<&'static str> {
            self.ops
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, s)| s == service)
                .map(|(op, _)| *op)
                .collect()
        }

        fn is_empty(&self) -> bool {
            self.ops.lock().unwrap().is_empty()
        }
    }

    impl CredentialBackend for GatedCredBackend {
        fn read(&self, service: &str) -> Result<Option<String>, String> {
            self.ops.lock().unwrap().push(("read", service.to_owned()));
            Ok(self.secrets.lock().unwrap().get(service).cloned())
        }

        fn write(&self, service: &str, _account: &str, secret: &str) -> Result<(), String> {
            self.ops.lock().unwrap().push(("write", service.to_owned()));
            let gate = self.write_gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.recv().unwrap();
            }
            self.secrets.lock().unwrap().insert(service.to_owned(), secret.to_owned());
            Ok(())
        }

        fn delete(&self, service: &str) -> Result<(), String> {
            self.ops.lock().unwrap().push(("delete", service.to_owned()));
            self.secrets.lock().unwrap().remove(service);
            Ok(())
        }
    }

    #[test]
    fn select_database_preserves_keychain_order_and_reuses_active_password() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let backend = Arc::new(GatedCredBackend::new(Some((entered_tx, release_rx))));
        let captured = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let captured_ref = Arc::clone(&captured);
        let connector: SessionConnector = Arc::new(move |_profile, password, _database| {
            let captured_ref = Arc::clone(&captured_ref);
            Box::pin(async move {
                captured_ref.lock().unwrap().push(password);
                Err(DbError::ConnectionFailed("captured".to_owned()))
            })
        });
        let bridge = WorkerBridge::spawn_with_connector_and_credentials(connector, backend.clone()).unwrap();

        let mut profile = ConnectionProfile::new_postgres("Greendale", "db.greendale.edu", "troy");
        profile.database = Some("campus".to_owned());
        profile.password_mode = PasswordMode::Keychain;
        let service = profile.credential_service();

        bridge.send(WorkerCmd::SaveCredential {
            req_id: RequestId::new(1),
            connection_id: profile.id,
            service: service.clone(),
            account: profile.user.clone(),
            secret: "troy_old".to_owned(),
        });
        entered_rx.recv().unwrap();

        bridge.send(WorkerCmd::SelectDatabase {
            session_id: SessionId::new(1),
            req_id: RequestId::new(2),
            profile: profile.clone(),
            prompt_password: None,
            database: "study".to_owned(),
        });
        bridge.send(WorkerCmd::DeleteCredential {
            req_id: RequestId::new(3),
            connection_id: profile.id,
            service: service.clone(),
        });
        // Give the worker loop a moment to enqueue SelectDatabase and DeleteCredential behind the gated write.
        std::thread::sleep(Duration::from_millis(50));
        release_tx.send(()).unwrap();

        let mut saw_failed = false;
        let mut saw_deleted = false;
        for _ in 0..400 {
            for ev in bridge.drain_events() {
                match ev {
                    WorkerEvent::OperationFailed { req_id, .. } if req_id == RequestId::new(2) => {
                        saw_failed = true;
                    }
                    WorkerEvent::CredentialDeleted { req_id, .. } if req_id == RequestId::new(3) => {
                        saw_deleted = true;
                    }
                    _ => {}
                }
            }
            if saw_failed && saw_deleted {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_failed && saw_deleted);
        assert_eq!(backend.ops_for(&service), ["write", "read", "delete"]);
        assert_eq!(*captured.lock().unwrap(), [Some("troy_old".to_owned())]);

        // Active session SelectDatabase reuses cached password with zero keychain reads.
        let active_backend = Arc::new(GatedCredBackend::new(None));
        let active_captured = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let active_captured_ref = Arc::clone(&active_captured);
        let sqlite_profile = ConnectionProfile::new_sqlite("Local", ":memory:");
        let active_connector: SessionConnector = Arc::new(move |_profile, password, _database| {
            let active_captured_ref = Arc::clone(&active_captured_ref);
            let sqlite_profile = sqlite_profile.clone();
            Box::pin(async move {
                active_captured_ref.lock().unwrap().push(password);
                connect_session(&sqlite_profile, None, None).await
            })
        });
        let active_bridge =
            WorkerBridge::spawn_with_connector_and_credentials(active_connector, active_backend.clone()).unwrap();
        active_bridge.send(WorkerCmd::Connect {
            session_id: SessionId::new(2),
            req_id: RequestId::new(10),
            profile: profile.clone(),
            prompt_password: Some("cached_abed".to_owned()),
            database: None,
            preferred_schema: None,
        });
        let mut connected = false;
        for _ in 0..400 {
            if active_bridge
                .drain_events()
                .iter()
                .any(|ev| matches!(ev, WorkerEvent::Connected { req_id, .. } if *req_id == RequestId::new(10)))
            {
                connected = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(connected);
        active_bridge.send(WorkerCmd::SelectDatabase {
            session_id: SessionId::new(2),
            req_id: RequestId::new(11),
            profile,
            prompt_password: None,
            database: "study".to_owned(),
        });
        let mut switched = false;
        for _ in 0..400 {
            if active_bridge
                .drain_events()
                .iter()
                .any(|ev| matches!(ev, WorkerEvent::SchemasAndObjectsLoaded { req_id, .. } if *req_id == RequestId::new(11)))
            {
                switched = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(switched);
        assert!(active_backend.is_empty());
        assert_eq!(
            *active_captured.lock().unwrap(),
            [Some("cached_abed".to_owned()), Some("cached_abed".to_owned())]
        );
    }
}
