use super::*;

use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Whitespace, Word};
use super::credentials::*;
use super::split::*;

pub(crate) const MAX_TRACKED_PG_SAVEPOINTS: usize = 64;

/// Live PostgreSQL transaction block state tracked across statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PostgresTxState {
    Idle,
    InTransaction,
    Aborted,
}

/// Snapshot of PostgreSQL `standard_conforming_strings` state at a named `SAVEPOINT`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PostgresSavepointMode {
    pub name: String,
    pub active_standard_conforming_strings: Option<bool>,
    pub session_standard_conforming_strings: Option<bool>,
}

/// Server encoding classification used when tracking PostgreSQL savepoint identifier truncation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PostgresServerEncoding {
    /// UTF-8 (`UTF8` / `UNICODE`): `truncate_identifier` truncates at UTF-8 char boundaries up to `max_identifier_length` bytes.
    Utf8,
    /// Single-byte encodings (`LATIN*`, `ISO_8859_*`, `KOI8*`, `WIN*`): 1 character = 1 byte on the server.
    SingleByte,
    /// Other multi-byte or ASCII-passthrough encodings (`EUC_*`, `SQL_ASCII`, `MULE_INTERNAL`): non-ASCII truncation is treated as untracked.
    Other,
}

impl PostgresServerEncoding {
    /// Classifies a PostgreSQL `server_encoding` setting string.
    #[must_use]
    pub fn from_pg_name(name: &str) -> Self {
        let upper = name.trim().to_ascii_uppercase();
        match upper.as_str() {
            "UTF8" | "UNICODE" => Self::Utf8,
            "LATIN1" | "LATIN2" | "LATIN3" | "LATIN4" | "LATIN5" | "LATIN6" | "LATIN7"
            | "LATIN8" | "LATIN9" | "LATIN10" | "ISO_8859_5" | "ISO_8859_6"
            | "ISO_8859_7" | "ISO_8859_8" | "KOI8R" | "KOI8U" | "WIN866" | "WIN874"
            | "WIN1250" | "WIN1251" | "WIN1252" | "WIN1253" | "WIN1254" | "WIN1255"
            | "WIN1256" | "WIN1257" | "WIN1258" => Self::SingleByte,
            _ => Self::Other,
        }
    }
}

pub(crate) const PG_DEFAULT_MAX_IDENT_BYTES: usize = 63;

/// Live PostgreSQL session string-escaping and transaction state tracked across queries.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PostgresSessionMode {
    pub standard_conforming_strings: bool,
    pub reset_standard_conforming_strings: Option<bool>,
    pub tx_state: Option<PostgresTxState>,
    pub session_standard_conforming_strings: Option<bool>,
    pub pre_tx_standard_conforming_strings: Option<bool>,
    pub savepoints: Vec<PostgresSavepointMode>,
    pub has_untracked_savepoints: bool,
    pub max_identifier_length: usize,
    pub server_encoding: Option<PostgresServerEncoding>,
}

fn truncate_pg_quoted_savepoint_name(
    raw: &str,
    max_ident_bytes: usize,
    server_encoding: Option<PostgresServerEncoding>,
) -> Option<String> {
    let limit = max_ident_bytes.max(1);
    if raw.len() >= limit && raw.as_bytes()[..limit].is_ascii() {
        return Some(raw[..limit].to_owned());
    }
    if raw.is_ascii() || server_encoding == Some(PostgresServerEncoding::Utf8) {
        let end = clamp_char_boundary(raw, limit);
        Some(raw[..end].to_owned())
    } else if server_encoding == Some(PostgresServerEncoding::SingleByte) {
        Some(raw.chars().take(limit).collect())
    } else {
        None
    }
}

impl PostgresSessionMode {
    /// Creates a [`PostgresSessionMode`] outside a transaction with an active `standard_conforming_strings` setting.
    pub const fn new(standard_conforming_strings: bool) -> Self {
        Self {
            standard_conforming_strings,
            reset_standard_conforming_strings: None,
            tx_state: Some(PostgresTxState::Idle),
            session_standard_conforming_strings: Some(standard_conforming_strings),
            pre_tx_standard_conforming_strings: Some(standard_conforming_strings),
            savepoints: Vec::new(),
            has_untracked_savepoints: false,
            max_identifier_length: PG_DEFAULT_MAX_IDENT_BYTES,
            server_encoding: None,
        }
    }

    /// Creates a [`PostgresSessionMode`] inside an active or aborted transaction with unknown
    /// pre-transaction state and possibly untracked prior savepoints.
    pub const fn in_transaction(
        standard_conforming_strings: bool,
        tx_state: PostgresTxState,
    ) -> Self {
        let is_idle = matches!(tx_state, PostgresTxState::Idle);
        Self {
            standard_conforming_strings,
            reset_standard_conforming_strings: None,
            tx_state: Some(tx_state),
            session_standard_conforming_strings: if is_idle {
                Some(standard_conforming_strings)
            } else {
                None
            },
            pre_tx_standard_conforming_strings: if is_idle {
                Some(standard_conforming_strings)
            } else {
                None
            },
            savepoints: Vec::new(),
            has_untracked_savepoints: !is_idle,
            max_identifier_length: PG_DEFAULT_MAX_IDENT_BYTES,
            server_encoding: None,
        }
    }

    /// Sets the PostgreSQL `RESET` default value (`pg_settings.reset_val`) for `standard_conforming_strings`.
    pub fn with_reset_val(mut self, reset_val: Option<bool>) -> Self {
        self.reset_standard_conforming_strings = reset_val;
        self
    }

    /// Sets the PostgreSQL identifier truncation byte limit (`max_identifier_length`).
    pub fn with_max_identifier_length(mut self, max_identifier_length: usize) -> Self {
        self.max_identifier_length = max_identifier_length.max(1);
        self
    }

    /// Sets the PostgreSQL server encoding classification used for savepoint truncation rules.
    pub fn with_server_encoding(mut self, server_encoding: Option<PostgresServerEncoding>) -> Self {
        self.server_encoding = server_encoding;
        self
    }

    /// Sets PostgreSQL's current transaction block state.
    pub fn with_tx_state(mut self, tx_state: Option<PostgresTxState>) -> Self {
        self.tx_state = tx_state;
        if matches!(tx_state, Some(PostgresTxState::Idle)) {
            self.savepoints.clear();
            self.has_untracked_savepoints = false;
            self.session_standard_conforming_strings = Some(self.standard_conforming_strings);
            self.pre_tx_standard_conforming_strings = Some(self.standard_conforming_strings);
        } else {
            self.savepoints.clear();
            self.has_untracked_savepoints = true;
            self.session_standard_conforming_strings = None;
            self.pre_tx_standard_conforming_strings = None;
        }
        self
    }

    /// Sets whether the connection is currently inside an explicit transaction block.
    pub fn with_in_transaction(self, in_tx: Option<bool>) -> Self {
        let tx_state = match in_tx {
            Some(true) => Some(PostgresTxState::InTransaction),
            Some(false) => Some(PostgresTxState::Idle),
            None => None,
        };
        self.with_tx_state(tx_state)
    }

    /// Appends a tracked savepoint snapshot to this session mode.
    pub fn with_savepoint(
        mut self,
        name: impl Into<String>,
        active_scs: Option<bool>,
        session_scs: Option<bool>,
    ) -> Self {
        if self.savepoints.len() >= MAX_TRACKED_PG_SAVEPOINTS {
            self.savepoints.clear();
            self.has_untracked_savepoints = true;
        }
        let raw_name = name.into();
        if let Some(truncated) = truncate_pg_quoted_savepoint_name(
            &raw_name,
            self.max_identifier_length,
            self.server_encoding,
        ) {
            self.savepoints.push(PostgresSavepointMode {
                name: truncated,
                active_standard_conforming_strings: active_scs,
                session_standard_conforming_strings: session_scs,
            });
        } else {
            self.savepoints.clear();
            self.has_untracked_savepoints = true;
        }
        self
    }
}

fn is_pg_select_like_toks(toks: &[CredTok]) -> bool {
    let mut trimmed = toks;
    while matches!(trimmed.last(), Some(CredTok::Punct(';'))) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if trimmed.iter().any(|tok| matches!(tok, CredTok::Punct(';'))) {
        return false;
    }
    let mut idx = 0usize;
    while matches!(trimmed.get(idx), Some(CredTok::Punct('('))) {
        idx += 1;
    }
    matches!(
        trimmed.get(idx),
        Some(CredTok::Word(w))
            if matches!(w.as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE")
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PgScsChange {
    SetSession(bool),
    SetLocal(bool),
    ResetSession,
    ResetLocal,
    DiscardAll,
    BeginTx,
    CommitTx { chain: bool },
    PrepareTx,
    RollbackTx { chain: bool },
    Savepoint(Option<String>),
    ReleaseSavepoint(Option<String>),
    RollbackToSavepoint(Option<String>),
    ReloadConf,
    UncertainSetting,
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PgScsTracker {
    pub(crate) active: Option<bool>,
    session: Option<bool>,
    reset_val: Option<bool>,
    pub(crate) tx_state: Option<PostgresTxState>,
    pre_tx: Option<bool>,
    savepoints: Vec<PostgresSavepointMode>,
    has_untracked_savepoints: bool,
    max_ident_bytes: usize,
    server_encoding: Option<PostgresServerEncoding>,
    pub(crate) saw_uncertain: bool,
}

impl PgScsTracker {
    pub(crate) fn from_mode(mode: &PostgresSessionMode) -> Self {
        Self {
            active: Some(mode.standard_conforming_strings),
            session: mode.session_standard_conforming_strings,
            reset_val: mode.reset_standard_conforming_strings,
            tx_state: mode.tx_state,
            pre_tx: mode.pre_tx_standard_conforming_strings,
            savepoints: mode.savepoints.clone(),
            has_untracked_savepoints: mode.has_untracked_savepoints,
            max_ident_bytes: mode.max_identifier_length.max(1),
            server_encoding: mode.server_encoding,
            saw_uncertain: false,
        }
    }

    pub(crate) fn from_mode_with_known_active(
        mode: &PostgresSessionMode,
        active_known: bool,
    ) -> Self {
        let mut tracker = Self::from_mode(mode);
        if !active_known {
            tracker.active = None;
        }
        tracker
    }

    pub(crate) fn to_session_mode(&self) -> PostgresSessionMode {
        PostgresSessionMode {
            standard_conforming_strings: self.active.unwrap_or(true),
            reset_standard_conforming_strings: self.reset_val,
            tx_state: self.tx_state,
            session_standard_conforming_strings: self.session,
            pre_tx_standard_conforming_strings: self.pre_tx,
            savepoints: self.savepoints.clone(),
            has_untracked_savepoints: self.has_untracked_savepoints,
            max_identifier_length: self.max_ident_bytes,
            server_encoding: self.server_encoding,
        }
    }

    pub(crate) fn apply(&mut self, stmt_sql: &str) {
        let _ = self.apply_with_fallback_scs(stmt_sql, true);
    }

    pub(super) fn apply_with_fallback_scs(&mut self, stmt_sql: &str, fallback_scs: bool) -> bool {
        let Some(change) = parse_inline_pg_scs_change(
            stmt_sql,
            self.active.unwrap_or(fallback_scs),
            self.tx_state,
            self.max_ident_bytes,
            self.server_encoding,
        ) else {
            return false;
        };
        let mut may_change_active = false;
        if self.tx_state == Some(PostgresTxState::Aborted) {
            match change {
                PgScsChange::CommitTx { chain } | PgScsChange::RollbackTx { chain } => {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    self.session = self.pre_tx;
                    self.active = self.pre_tx;
                    self.tx_state = Some(if chain {
                        PostgresTxState::InTransaction
                    } else {
                        PostgresTxState::Idle
                    });
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
                PgScsChange::PrepareTx => {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    self.session = self.pre_tx;
                    self.active = self.pre_tx;
                    self.tx_state = Some(PostgresTxState::Idle);
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
                PgScsChange::RollbackToSavepoint(maybe_name) => {
                    if let Some(ref name) = maybe_name
                        && let Some(pos) = self.savepoints.iter().rposition(|sp| sp.name == *name)
                    {
                        let saved = &self.savepoints[pos];
                        self.active = saved.active_standard_conforming_strings;
                        self.session = saved.session_standard_conforming_strings;
                        self.savepoints.truncate(pos + 1);
                        self.tx_state = Some(PostgresTxState::InTransaction);
                        may_change_active = true;
                    } else if maybe_name.is_none() || self.has_untracked_savepoints {
                        self.savepoints.clear();
                        self.has_untracked_savepoints = true;
                        self.active = None;
                        self.session = None;
                        self.tx_state = None;
                        may_change_active = true;
                    }
                }
                _ => {}
            }
            if self.active.is_none() {
                self.saw_uncertain = true;
            }
            return may_change_active && self.active.is_none();
        }
        match change {
            PgScsChange::BeginTx => match self.tx_state {
                Some(PostgresTxState::InTransaction | PostgresTxState::Aborted) => {}
                Some(PostgresTxState::Idle) => {
                    self.tx_state = Some(PostgresTxState::InTransaction);
                    self.pre_tx = self.session;
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                }
                None => {
                    self.tx_state = Some(PostgresTxState::InTransaction);
                    self.pre_tx = None;
                    self.savepoints.clear();
                    self.has_untracked_savepoints = true;
                }
            },
            PgScsChange::CommitTx { chain } => match self.tx_state {
                Some(PostgresTxState::Idle) => {}
                Some(PostgresTxState::InTransaction) => {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    self.active = self.session;
                    self.tx_state = Some(if chain {
                        PostgresTxState::InTransaction
                    } else {
                        PostgresTxState::Idle
                    });
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
                Some(PostgresTxState::Aborted) => {}
                None => {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    if self.session != self.pre_tx {
                        self.session = None;
                        self.active = None;
                    } else {
                        self.active = self.session;
                    }
                    self.tx_state = if chain {
                        None
                    } else {
                        Some(PostgresTxState::Idle)
                    };
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
            },
            PgScsChange::PrepareTx => match self.tx_state {
                Some(PostgresTxState::Idle) => {}
                Some(PostgresTxState::InTransaction) => {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    self.active = self.session;
                    self.tx_state = Some(PostgresTxState::Idle);
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
                Some(PostgresTxState::Aborted) => {}
                None => {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    if self.session != self.pre_tx {
                        self.session = None;
                        self.active = None;
                    } else {
                        self.active = self.session;
                    }
                    self.tx_state = Some(PostgresTxState::Idle);
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
            },
            PgScsChange::RollbackTx { chain } => {
                if self.tx_state != Some(PostgresTxState::Idle) {
                    self.savepoints.clear();
                    self.has_untracked_savepoints = false;
                    let prev_none = self.tx_state.is_none();
                    self.session = self.pre_tx;
                    self.active = self.pre_tx;
                    self.tx_state = if prev_none && chain {
                        None
                    } else if chain {
                        Some(PostgresTxState::InTransaction)
                    } else {
                        Some(PostgresTxState::Idle)
                    };
                    self.pre_tx = self.session;
                    may_change_active = true;
                }
            }
            PgScsChange::Savepoint(maybe_name) => {
                if self.tx_state != Some(PostgresTxState::Idle) {
                    if let Some(name) = maybe_name {
                        if self.savepoints.len() >= MAX_TRACKED_PG_SAVEPOINTS {
                            self.savepoints.clear();
                            self.has_untracked_savepoints = true;
                        }
                        self.savepoints.push(PostgresSavepointMode {
                            name,
                            active_standard_conforming_strings: self.active,
                            session_standard_conforming_strings: self.session,
                        });
                    } else {
                        self.savepoints.clear();
                        self.has_untracked_savepoints = true;
                    }
                }
            }
            PgScsChange::ReleaseSavepoint(maybe_name) => {
                if self.tx_state != Some(PostgresTxState::Idle) {
                    if let Some(ref name) = maybe_name
                        && let Some(pos) = self.savepoints.iter().rposition(|sp| sp.name == *name)
                    {
                        self.savepoints.truncate(pos);
                    } else if maybe_name.is_none() || self.has_untracked_savepoints {
                        self.savepoints.clear();
                        self.has_untracked_savepoints = true;
                        self.tx_state = None;
                    } else if self.tx_state == Some(PostgresTxState::InTransaction) {
                        self.tx_state = Some(PostgresTxState::Aborted);
                    }
                }
            }
            PgScsChange::RollbackToSavepoint(maybe_name) => {
                if self.tx_state != Some(PostgresTxState::Idle) {
                    if let Some(ref name) = maybe_name
                        && let Some(pos) = self.savepoints.iter().rposition(|sp| sp.name == *name)
                    {
                        let saved = &self.savepoints[pos];
                        self.active = saved.active_standard_conforming_strings;
                        self.session = saved.session_standard_conforming_strings;
                        self.savepoints.truncate(pos + 1);
                        may_change_active = true;
                    } else if maybe_name.is_none() || self.has_untracked_savepoints {
                        self.savepoints.clear();
                        self.has_untracked_savepoints = true;
                        self.active = None;
                        self.session = None;
                        self.tx_state = None;
                        may_change_active = true;
                    } else if self.tx_state == Some(PostgresTxState::InTransaction) {
                        self.tx_state = Some(PostgresTxState::Aborted);
                    }
                }
            }
            PgScsChange::SetSession(val) => {
                self.session = Some(val);
                self.active = Some(val);
                if self.tx_state == Some(PostgresTxState::Idle) {
                    self.pre_tx = Some(val);
                }
                may_change_active = true;
            }
            PgScsChange::SetLocal(val) => match self.tx_state {
                Some(PostgresTxState::InTransaction) => {
                    self.active = Some(val);
                    may_change_active = true;
                }
                Some(PostgresTxState::Idle | PostgresTxState::Aborted) => {}
                None => {
                    self.active = None;
                    may_change_active = true;
                }
            },
            PgScsChange::ResetSession => {
                self.session = self.reset_val;
                self.active = self.reset_val;
                if self.tx_state == Some(PostgresTxState::Idle) {
                    self.pre_tx = self.reset_val;
                }
                may_change_active = true;
            }
            PgScsChange::ResetLocal => match self.tx_state {
                Some(PostgresTxState::InTransaction) => {
                    self.active = self.reset_val;
                    may_change_active = true;
                }
                Some(PostgresTxState::Idle | PostgresTxState::Aborted) => {}
                None => {
                    self.active = None;
                    may_change_active = true;
                }
            },
            PgScsChange::DiscardAll => match self.tx_state {
                Some(PostgresTxState::Idle) => {
                    self.session = self.reset_val;
                    self.active = self.reset_val;
                    self.pre_tx = self.reset_val;
                    may_change_active = true;
                }
                Some(PostgresTxState::InTransaction | PostgresTxState::Aborted) => {}
                None => {
                    self.session = None;
                    self.active = None;
                    may_change_active = true;
                }
            },
            PgScsChange::ReloadConf => {
                self.reset_val = None;
            }
            PgScsChange::UncertainSetting
                if self.active.is_some()
                    || !postgres_slice_has_multiple_statements(stmt_sql, !fallback_scs) =>
            {
                self.active = None;
                self.session = None;
                if self.tx_state != Some(PostgresTxState::InTransaction) {
                    self.pre_tx = None;
                }
                may_change_active = true;
            }
            PgScsChange::Uncertain | PgScsChange::UncertainSetting => {
                self.active = None;
                self.session = None;
                self.tx_state = None;
                self.pre_tx = None;
                self.savepoints.clear();
                self.has_untracked_savepoints = true;
                may_change_active = true;
            }
        }
        if self.active.is_none() {
            self.saw_uncertain = true;
        }
        may_change_active && self.active.is_none()
    }
}

pub(crate) fn parse_pg_bool_guc(raw: &str) -> Option<bool> {
    if raw == "1" {
        return Some(true);
    }
    if raw == "0" {
        return Some(false);
    }
    match raw.to_ascii_lowercase().as_str() {
        "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" => Some(true),
        "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" => Some(false),
        _ => None,
    }
}

fn eval_pg_set_config_bool_arg(
    index: &CredTokIndex<'_>,
    range: std::ops::Range<usize>,
) -> Option<bool> {
    let stripped = index.strip_wrapping_parens(range.clone());
    match &index.toks[stripped.clone()] {
        [CredTok::Word(w) | CredTok::DoubleQuoted(w) | CredTok::Number(w)] => parse_pg_bool_guc(w),
        _ => pg_eval_strict_string_literal(index, range).and_then(|s| parse_pg_bool_guc(&s)),
    }
}

pub(super) struct SetConfigCallArgs {
    pub(super) setting: std::ops::Range<usize>,
    pub(super) value: std::ops::Range<usize>,
    pub(super) is_local: Option<std::ops::Range<usize>>,
}

pub(super) fn visit_set_config_calls<T>(
    toks: &[CredTok],
    mut f: impl FnMut(SetConfigCallArgs) -> std::ops::ControlFlow<T>,
) -> Option<T> {
    enum StackEntry {
        SetConfig {
            arg_start: usize,
            args: Vec<std::ops::Range<usize>>,
        },
        Paren,
        Bracket,
    }

    let mut call_stack: Vec<StackEntry> = Vec::new();
    let mut open_parens = 0usize;
    let mut open_brackets = 0usize;

    for (idx, tok) in toks.iter().enumerate() {
        match tok {
            CredTok::Punct('(') => {
                let is_set_config = idx > 0
                    && matches!(
                        &toks[idx - 1],
                        CredTok::Word(name) | CredTok::DoubleQuoted(name)
                            if name.eq_ignore_ascii_case("SET_CONFIG")
                    );
                open_parens += 1;
                call_stack.push(if is_set_config {
                    StackEntry::SetConfig {
                        arg_start: idx + 1,
                        args: Vec::new(),
                    }
                } else {
                    StackEntry::Paren
                });
            }
            CredTok::Punct('[') => {
                open_brackets += 1;
                call_stack.push(StackEntry::Bracket);
            }
            CredTok::Punct(',') => {
                if let Some(StackEntry::SetConfig { arg_start, args }) = call_stack.last_mut() {
                    args.push(*arg_start..idx);
                    *arg_start = idx + 1;
                }
            }
            CredTok::Punct(']') if open_brackets > 0 => {
                while let Some(entry) = call_stack.pop() {
                    match entry {
                        StackEntry::Bracket => {
                            open_brackets -= 1;
                            break;
                        }
                        StackEntry::Paren | StackEntry::SetConfig { .. } => {
                            open_parens -= 1;
                        }
                    }
                }
            }
            CredTok::Punct(')') if open_parens > 0 => {
                let mut closed = None;
                while let Some(entry) = call_stack.pop() {
                    match entry {
                        StackEntry::Bracket => {
                            open_brackets -= 1;
                        }
                        StackEntry::Paren => {
                            open_parens -= 1;
                            break;
                        }
                        StackEntry::SetConfig { arg_start, args } => {
                            open_parens -= 1;
                            closed = Some((arg_start, args));
                            break;
                        }
                    }
                }
                let Some((arg_start, mut args)) = closed else {
                    continue;
                };
                args.push(arg_start..idx);
                if args.len() < 2 {
                    continue;
                }
                let mut setting_arg: Option<std::ops::Range<usize>> = None;
                let mut value_arg: Option<std::ops::Range<usize>> = None;
                let mut local_arg: Option<std::ops::Range<usize>> = None;
                let mut positional_idx = 0usize;
                let mut seen_named = false;
                for arg_range in args {
                    let named = match &toks[arg_range.clone()] {
                        [
                            CredTok::Word(p) | CredTok::DoubleQuoted(p),
                            CredTok::Punct('='),
                            CredTok::Punct('>'),
                            ..,
                        ]
                        | [
                            CredTok::Word(p) | CredTok::DoubleQuoted(p),
                            CredTok::Punct(':'),
                            CredTok::Punct('='),
                            ..,
                        ] => Some((p.as_str(), (arg_range.start + 3)..arg_range.end)),
                        _ => None,
                    };
                    if let Some((param, val_range)) = named {
                        seen_named = true;
                        if param.eq_ignore_ascii_case("setting_name") {
                            setting_arg = Some(val_range);
                        } else if param.eq_ignore_ascii_case("new_value") {
                            value_arg = Some(val_range);
                        } else if param.eq_ignore_ascii_case("is_local") {
                            local_arg = Some(val_range);
                        }
                    } else if !seen_named {
                        match positional_idx {
                            0 => setting_arg = Some(arg_range),
                            1 => value_arg = Some(arg_range),
                            2 => local_arg = Some(arg_range),
                            _ => {}
                        }
                        positional_idx += 1;
                    }
                }
                let (Some(setting), Some(value)) = (setting_arg, value_arg) else {
                    continue;
                };
                if let std::ops::ControlFlow::Break(res) = f(SetConfigCallArgs {
                    setting,
                    value,
                    is_local: local_arg,
                }) {
                    return Some(res);
                }
            }
            _ => {}
        }
    }
    None
}

fn pg_savepoint_ident(
    tok: &CredTok,
    max_ident_bytes: usize,
    server_encoding: Option<PostgresServerEncoding>,
) -> Option<Option<String>> {
    let limit = max_ident_bytes.max(1);
    match tok {
        CredTok::Word(w) => {
            if w.len() >= limit && w.as_bytes()[..limit].is_ascii() {
                Some(Some(w[..limit].to_ascii_lowercase()))
            } else if w.is_ascii() || server_encoding == Some(PostgresServerEncoding::Utf8) {
                let lower = w.to_ascii_lowercase();
                let end = clamp_char_boundary(&lower, limit);
                Some(Some(lower[..end].to_owned()))
            } else {
                // Single-byte and Other encodings can apply locale-dependent high-bit folding or unknown byte widths.
                Some(None)
            }
        }
        CredTok::DoubleQuoted(s) if !s.is_empty() => {
            Some(truncate_pg_quoted_savepoint_name(s, limit, server_encoding))
        }
        _ => None,
    }
}

fn pg_parse_tx_end_chain(rest: &[CredTok]) -> Option<bool> {
    let trimmed = match rest.last() {
        Some(CredTok::Punct(';')) => &rest[..rest.len() - 1],
        _ => rest,
    };
    let after_scope = match trimmed {
        [CredTok::Word(scope), tail @ ..] if scope == "WORK" || scope == "TRANSACTION" => tail,
        _ => trimmed,
    };
    match after_scope {
        [] => Some(false),
        [CredTok::Word(and_kw), CredTok::Word(chain_kw)]
            if and_kw == "AND" && chain_kw == "CHAIN" =>
        {
            Some(true)
        }
        [CredTok::Word(and_kw), CredTok::Word(no_kw), CredTok::Word(chain_kw)]
            if and_kw == "AND" && no_kw == "NO" && chain_kw == "CHAIN" =>
        {
            Some(false)
        }
        _ => None,
    }
}

fn pg_is_unconditional_single_set_config_select(toks: &[CredTok], index: &CredTokIndex<'_>) -> bool {
    let trimmed = if toks
        .last()
        .is_some_and(|t| matches!(t, CredTok::Punct(';')))
    {
        &toks[..toks.len() - 1]
    } else {
        toks
    };
    if !matches!(trimmed.first(), Some(CredTok::Word(s)) if s == "SELECT") {
        return false;
    }
    let fn_pos = match trimmed.get(1..) {
        Some(
            [
                CredTok::Word(schema) | CredTok::DoubleQuoted(schema),
                CredTok::Punct('.'),
                CredTok::Word(f) | CredTok::DoubleQuoted(f),
                CredTok::Punct('('),
                ..,
            ],
        ) if schema.eq_ignore_ascii_case("PG_CATALOG") && f.eq_ignore_ascii_case("SET_CONFIG") => 3,
        Some([CredTok::Word(f) | CredTok::DoubleQuoted(f), CredTok::Punct('('), ..])
            if f.eq_ignore_ascii_case("SET_CONFIG") =>
        {
            1
        }
        _ => return false,
    };
    let open_idx = fn_pos + 1;
    let close_idx = index.matching_close[open_idx];
    if close_idx <= open_idx || close_idx >= trimmed.len() {
        return false;
    }
    match &trimmed[(close_idx + 1)..] {
        []
        | [CredTok::Word(_) | CredTok::DoubleQuoted(_)] => true,
        [CredTok::Word(as_kw), CredTok::Word(_) | CredTok::DoubleQuoted(_)] if as_kw == "AS" => {
            true
        }
        _ => false,
    }
}

fn parse_inline_pg_scs_set_config(toks: &[CredTok]) -> Option<PgScsChange> {
    let index = CredTokIndex::new(toks);
    let is_unconditional = pg_is_unconditional_single_set_config_select(toks, &index);
    let mut call_count = 0usize;
    let mut definite_change: Option<PgScsChange> = None;
    let mut may_touch_scs = false;

    let _: Option<()> = visit_set_config_calls(toks, |call| {
        call_count += 1;
        let Some(setting_name) = pg_eval_strict_string_literal(&index, call.setting) else {
            may_touch_scs = true;
            return std::ops::ControlFlow::Break(());
        };
        if !setting_name.eq_ignore_ascii_case("standard_conforming_strings") {
            return std::ops::ControlFlow::Continue(());
        }
        may_touch_scs = true;
        if !is_unconditional || call_count > 1 {
            definite_change = None;
            return std::ops::ControlFlow::Break(());
        }
        let Some(local_range) = call.is_local else {
            definite_change = None;
            return std::ops::ControlFlow::Break(());
        };
        let Some(is_local) = eval_pg_set_config_bool_arg(&index, local_range) else {
            definite_change = None;
            return std::ops::ControlFlow::Break(());
        };
        if pg_expr_is_null(&index, call.value.clone(), 0) {
            definite_change = Some(if is_local {
                PgScsChange::ResetLocal
            } else {
                PgScsChange::ResetSession
            });
        } else if let Some(val) = eval_pg_set_config_bool_arg(&index, call.value) {
            definite_change = Some(if is_local {
                PgScsChange::SetLocal(val)
            } else {
                PgScsChange::SetSession(val)
            });
        } else {
            definite_change = None;
            return std::ops::ControlFlow::Break(());
        }
        std::ops::ControlFlow::Continue(())
    });

    if let Some(change) = definite_change
        && call_count == 1
        && is_unconditional
    {
        return Some(change);
    }
    if may_touch_scs {
        if is_pg_select_like_toks(toks) {
            Some(PgScsChange::UncertainSetting)
        } else {
            Some(PgScsChange::Uncertain)
        }
    } else {
        None
    }
}

pub(crate) fn parse_inline_pg_scs_change(
    stmt_sql: &str,
    active_scs: bool,
    tx_state: Option<PostgresTxState>,
    max_ident_bytes: usize,
    server_encoding: Option<PostgresServerEncoding>,
) -> Option<PgScsChange> {
    let has_scs_kw = contains_ascii_ci(stmt_sql, "standard_conforming_strings");
    let has_set_config = contains_ascii_ci(stmt_sql, "set_config");
    let has_reset = contains_ascii_ci(stmt_sql, "reset");
    let has_discard = contains_ascii_ci(stmt_sql, "discard");
    let has_reload = contains_ascii_ci(stmt_sql, "pg_reload_conf");
    let has_proc_or_exec = contains_ascii_ci(stmt_sql, "call")
        || contains_ascii_ci(stmt_sql, "execute")
        || contains_ascii_ci(stmt_sql, "do");
    let has_tx_kw = contains_ascii_ci(stmt_sql, "begin")
        || contains_ascii_ci(stmt_sql, "start")
        || contains_ascii_ci(stmt_sql, "commit")
        || contains_ascii_ci(stmt_sql, "end")
        || contains_ascii_ci(stmt_sql, "rollback")
        || contains_ascii_ci(stmt_sql, "abort")
        || contains_ascii_ci(stmt_sql, "savepoint")
        || contains_ascii_ci(stmt_sql, "release")
        || contains_ascii_ci(stmt_sql, "prepare");
    let has_any_tx = !matches!(tx_state, Some(PostgresTxState::Idle)) || has_tx_kw;
    if !has_scs_kw
        && !has_set_config
        && !has_reset
        && !has_discard
        && !has_reload
        && !has_proc_or_exec
        && !has_tx_kw
    {
        return None;
    }

    let toks = tokenize_statement_for_credentials_with_mode(
        DbEngine::Postgres,
        stmt_sql,
        MysqlQuoteMode::DEFAULT,
        MysqlCommentPolicy::UnconditionalOnly,
        active_scs,
    );
    match toks.as_slice() {
        [CredTok::Word(a), rest @ ..] if a == "SET" => {
            let (is_local, after_scope) = match rest {
                [CredTok::Word(scope), tail @ ..] if scope == "LOCAL" => (true, tail),
                [CredTok::Word(scope), tail @ ..] if scope == "SESSION" => (false, tail),
                _ => (false, rest),
            };
            if let [
                CredTok::Word(guc) | CredTok::DoubleQuoted(guc),
                op_and_val @ ..,
            ] = after_scope
                && guc.eq_ignore_ascii_case("standard_conforming_strings")
            {
                let rhs = match op_and_val {
                    [CredTok::Punct('='), tail @ ..] => Some(tail),
                    [CredTok::Word(op), tail @ ..] if op == "TO" => Some(tail),
                    _ => None,
                };
                if let Some(val_toks) = rhs {
                    match val_toks {
                        [CredTok::Word(v)] if v == "DEFAULT" => {
                            return Some(if is_local {
                                PgScsChange::ResetLocal
                            } else {
                                PgScsChange::ResetSession
                            });
                        }
                        [
                            CredTok::Word(v)
                            | CredTok::Literal(v)
                            | CredTok::DoubleQuoted(v)
                            | CredTok::Number(v),
                        ] => {
                            if let Some(val) = parse_pg_bool_guc(v) {
                                return Some(if is_local {
                                    PgScsChange::SetLocal(val)
                                } else {
                                    PgScsChange::SetSession(val)
                                });
                            }
                            return Some(PgScsChange::Uncertain);
                        }
                        _ => return Some(PgScsChange::Uncertain),
                    }
                }
                return Some(PgScsChange::Uncertain);
            }
        }
        [CredTok::Word(a), CredTok::Word(b)]
            if a == "RESET"
                && (b == "ALL" || b.eq_ignore_ascii_case("standard_conforming_strings")) =>
        {
            return Some(PgScsChange::ResetSession);
        }
        [CredTok::Word(a), CredTok::DoubleQuoted(b)]
            if a == "RESET" && b.eq_ignore_ascii_case("standard_conforming_strings") =>
        {
            return Some(PgScsChange::ResetSession);
        }
        [CredTok::Word(a), CredTok::Word(b)] if a == "DISCARD" && b == "ALL" => {
            return Some(PgScsChange::DiscardAll);
        }
        [CredTok::Word(a), rest @ ..]
            if a == "BEGIN" && !matches!(rest.first(), Some(CredTok::Word(b)) if b == "ATOMIC") =>
        {
            return Some(PgScsChange::BeginTx);
        }
        [CredTok::Word(a), CredTok::Word(b), ..] if a == "START" && b == "TRANSACTION" => {
            return Some(PgScsChange::BeginTx);
        }
        [CredTok::Word(a), rest @ ..]
            if (a == "COMMIT" || a == "END")
                && !matches!(rest.first(), Some(CredTok::Word(w)) if w == "PREPARED") =>
        {
            if let Some(chain) = pg_parse_tx_end_chain(rest) {
                return Some(PgScsChange::CommitTx { chain });
            }
        }
        [CredTok::Word(a), CredTok::Word(b), ..] if a == "PREPARE" && b == "TRANSACTION" => {
            return Some(PgScsChange::PrepareTx);
        }
        [CredTok::Word(a), name_tok, ..] if a == "SAVEPOINT" => {
            if has_any_tx
                && let Some(name) = pg_savepoint_ident(name_tok, max_ident_bytes, server_encoding)
            {
                return Some(PgScsChange::Savepoint(name));
            }
        }
        [CredTok::Word(a), rest @ ..] if a == "RELEASE" => {
            let name_tok = match rest {
                [CredTok::Word(sp), tok, ..] if sp == "SAVEPOINT" => Some(tok),
                [tok, ..] => Some(tok),
                _ => None,
            };
            if has_any_tx
                && let Some(tok) = name_tok
                && let Some(name) = pg_savepoint_ident(tok, max_ident_bytes, server_encoding)
            {
                return Some(PgScsChange::ReleaseSavepoint(name));
            }
        }
        [CredTok::Word(a), rest @ ..]
            if (a == "ROLLBACK" || a == "ABORT")
                && !matches!(rest.first(), Some(CredTok::Word(w)) if w == "PREPARED") =>
        {
            let sp_tail = if a == "ROLLBACK" {
                match rest {
                    [CredTok::Word(w), tail @ ..] if w == "TO" => Some(tail),
                    [CredTok::Word(scope), CredTok::Word(to), tail @ ..]
                        if (scope == "WORK" || scope == "TRANSACTION") && to == "TO" =>
                    {
                        Some(tail)
                    }
                    _ => None,
                }
            } else {
                None
            };
            if let Some(tail) = sp_tail {
                let name_tok = match tail {
                    [CredTok::Word(sp), tok, ..] if sp == "SAVEPOINT" => Some(tok),
                    [tok, ..] => Some(tok),
                    _ => None,
                };
                if has_any_tx
                    && let Some(tok) = name_tok
                    && let Some(name) = pg_savepoint_ident(tok, max_ident_bytes, server_encoding)
                {
                    return Some(PgScsChange::RollbackToSavepoint(name));
                }
            } else if let Some(chain) = pg_parse_tx_end_chain(rest) {
                return Some(PgScsChange::RollbackTx { chain });
            }
        }
        [CredTok::Word(a), ..] if a == "CALL" || a == "EXECUTE" => {
            return Some(PgScsChange::Uncertain);
        }
        [CredTok::Word(a), rest @ ..]
            if a == "EXPLAIN" && rest.iter().any(|t| matches!(t, CredTok::Word(w) if w == "EXECUTE")) =>
        {
            return Some(PgScsChange::Uncertain);
        }
        [CredTok::Word(a), ..]
            if a == "DO"
                && (has_scs_kw
                    || has_set_config
                    || has_reset
                    || has_discard
                    || contains_ascii_ci(stmt_sql, "set")) =>
        {
            return Some(PgScsChange::Uncertain);
        }
        _ => {}
    }

    if has_reload {
        return Some(PgScsChange::ReloadConf);
    }
    if has_set_config {
        return parse_inline_pg_scs_set_config(&toks);
    }
    None
}

/// Rewrites PostgreSQL ordinary `'...'` / `N'...'` string literals containing backslashes into
/// `E'...'` syntax when `standard_conforming_strings = off` so SQL AST parsers handle `\'` escapes.
pub(crate) fn pg_normalize_legacy_escape_strings(sql: &str) -> std::borrow::Cow<'_, str> {
    if !sql.contains('\\') || !sql.contains('\'') {
        return std::borrow::Cow::Borrowed(sql);
    }
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut copied_up_to = 0usize;
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let mut dollar_tag: Option<String> = None;

    let push_prefix_e = |out: &mut String, sql: &str, copied_up_to: &mut usize, lit_start: usize, skip_prefix: usize| {
        if out.is_empty() {
            out.reserve(sql.len() + 16);
        }
        out.push_str(&sql[*copied_up_to..lit_start]);
        let need_space = out
            .chars()
            .next_back()
            .is_some_and(|c| is_ident_continue_for_engine(DbEngine::Postgres, c));
        if need_space {
            out.push(' ');
        }
        out.push('E');
        *copied_up_to = lit_start + skip_prefix;
    };

    while i < len {
        if let Some(ref tag) = dollar_tag {
            if bytes[i] == b'$' && sql[i..].starts_with(tag.as_str()) {
                i += tag.len();
                dollar_tag = None;
            } else {
                i += char_len_at(sql, i);
            }
            continue;
        }

        match state {
            ScanState::Normal => {
                if bytes[i] == b'\'' {
                    let lit_start = i;
                    i += 1;
                    let mut saw_bs = false;
                    while i < len {
                        if bytes[i] == b'\\' {
                            saw_bs = true;
                            i += 1;
                            if i < len {
                                i += char_len_at(sql, i);
                            }
                        } else if bytes[i] == b'\'' {
                            i += 1;
                            if i < len && bytes[i] == b'\'' {
                                i += 1;
                            } else {
                                break;
                            }
                        } else {
                            i += char_len_at(sql, i);
                        }
                    }
                    if saw_bs {
                        push_prefix_e(&mut out, sql, &mut copied_up_to, lit_start, 0);
                    }
                } else if (bytes[i] == b'N' || bytes[i] == b'n')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                {
                    let lit_start = i;
                    i += 2;
                    let mut saw_bs = false;
                    while i < len {
                        if bytes[i] == b'\\' {
                            saw_bs = true;
                            i += 1;
                            if i < len {
                                i += char_len_at(sql, i);
                            }
                        } else if bytes[i] == b'\'' {
                            i += 1;
                            if i < len && bytes[i] == b'\'' {
                                i += 1;
                            } else {
                                break;
                            }
                        } else {
                            i += char_len_at(sql, i);
                        }
                    }
                    if saw_bs {
                        push_prefix_e(&mut out, sql, &mut copied_up_to, lit_start, 1);
                    }
                } else if (bytes[i] == b'E' || bytes[i] == b'e')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                {
                    i += 2;
                    state = ScanState::EscapeSingleQuote;
                } else if (bytes[i] == b'U' || bytes[i] == b'u')
                    && i + 2 < len
                    && bytes[i + 1] == b'&'
                    && bytes[i + 2] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                {
                    i += 3;
                    state = ScanState::PlainSingleQuote;
                } else if matches!(bytes[i], b'X' | b'x' | b'B' | b'b')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                {
                    i += 2;
                    state = ScanState::PlainSingleQuote;
                } else if bytes[i] == b'"' {
                    i += 1;
                    state = ScanState::DoubleQuote;
                } else if is_dash_comment_start(DbEngine::Postgres, sql, i) {
                    i += 2;
                    state = ScanState::LineComment;
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    i += 2;
                    state = ScanState::BlockComment(1);
                } else if bytes[i] == b'$'
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                    && let Some(tag) = parse_dollar_tag(&sql[i..])
                {
                    i += tag.len();
                    dollar_tag = Some(tag.to_owned());
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::EscapeSingleQuote => {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(sql, i);
                    }
                } else if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::PlainSingleQuote | ScanState::SingleQuote => {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::DoubleQuote => {
                if bytes[i] == b'"' {
                    i += 1;
                    if i < len && bytes[i] == b'"' {
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::LineComment => {
                if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    state = ScanState::Normal;
                }
                i += char_len_at(sql, i);
            }
            ScanState::BlockComment(depth) => {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    state = ScanState::BlockComment(depth + 1);
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    state = if depth <= 1 {
                        ScanState::Normal
                    } else {
                        ScanState::BlockComment(depth - 1)
                    };
                    i += 2;
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::BacktickQuote | ScanState::BracketQuote => {
                i += char_len_at(sql, i);
            }
        }
    }

    if out.is_empty() {
        std::borrow::Cow::Borrowed(sql)
    } else {
        out.push_str(&sql[copied_up_to..]);
        std::borrow::Cow::Owned(out)
    }
}

pub(super) fn parse_pg_byte_escape(bytes: &[u8], i: usize) -> Option<(u8, usize)> {
    if bytes.get(i) != Some(&b'\\') {
        return None;
    }
    let next = *bytes.get(i + 1)?;
    if next == b'x' {
        let mut val = 0u8;
        let mut end = i + 2;
        while end < bytes.len() && end < i + 4 {
            let digit = match bytes[end] {
                b'0'..=b'9' => bytes[end] - b'0',
                b'a'..=b'f' => bytes[end] - b'a' + 10,
                b'A'..=b'F' => bytes[end] - b'A' + 10,
                _ => break,
            };
            val = val * 16 + digit;
            end += 1;
        }
        (end > i + 2).then_some((val, end))
    } else if (b'0'..=b'7').contains(&next) {
        let mut val = 0u8;
        let mut end = i + 1;
        while end < bytes.len() && end < i + 4 && (b'0'..=b'7').contains(&bytes[end]) {
            val = val.wrapping_mul(8).wrapping_add(bytes[end] - b'0');
            end += 1;
        }
        Some((val, end))
    } else {
        None
    }
}

fn normalize_pg_escape_literal_bytes(body: &str) -> std::borrow::Cow<'_, str> {
    if !body.contains('\\') {
        return std::borrow::Cow::Borrowed(body);
    }
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut copied = 0usize;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'\\' {
            if let Some((first_byte, mut run_end)) = parse_pg_byte_escape(bytes, i) {
                let run_start = i;
                let mut run_bytes = vec![first_byte];
                while let Some((next_byte, next_end)) = parse_pg_byte_escape(bytes, run_end) {
                    run_bytes.push(next_byte);
                    run_end = next_end;
                }
                if run_bytes.iter().any(|&b| b >= 0x80)
                    && !run_bytes.contains(&0)
                    && let Ok(decoded) = std::str::from_utf8(&run_bytes)
                {
                    if out.is_empty() {
                        out.reserve(body.len());
                    }
                    out.push_str(&body[copied..run_start]);
                    out.push_str(decoded);
                    copied = run_end;
                }
                i = run_end;
            } else {
                i += 1;
                if i < len {
                    i += char_len_at(body, i);
                }
            }
        } else {
            i += char_len_at(body, i);
        }
    }

    if out.is_empty() {
        std::borrow::Cow::Borrowed(body)
    } else {
        out.push_str(&body[copied..]);
        std::borrow::Cow::Owned(out)
    }
}

fn pg_normalize_byte_escapes_for_parser(sql: &str) -> std::borrow::Cow<'_, str> {
    if !sql.contains('\\') || !sql.contains('\'') {
        return std::borrow::Cow::Borrowed(sql);
    }
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut copied_up_to = 0usize;
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let mut dollar_tag: Option<String> = None;
    let mut escape_cont = EscapeContinuation::None;

    while i < len {
        if let Some(ref tag) = dollar_tag {
            if bytes[i] == b'$' && sql[i..].starts_with(tag.as_str()) {
                i += tag.len();
                dollar_tag = None;
            } else {
                i += char_len_at(sql, i);
            }
            continue;
        }

        match state {
            ScanState::Normal => {
                if ((bytes[i] == b'E' || bytes[i] == b'e')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i))
                    || (bytes[i] == b'\'' && escape_cont == EscapeContinuation::AfterNewline)
                {
                    let body_start = if bytes[i] == b'\'' { i + 1 } else { i + 2 };
                    let mut j = body_start;
                    let mut body_end = len;
                    let mut closed = false;
                    while j < len {
                        if bytes[j] == b'\\' {
                            j += 1;
                            if j < len {
                                j += char_len_at(sql, j);
                            }
                        } else if bytes[j] == b'\'' {
                            if j + 1 < len && bytes[j + 1] == b'\'' {
                                j += 2;
                            } else {
                                body_end = j;
                                j += 1;
                                closed = true;
                                break;
                            }
                        } else {
                            j += char_len_at(sql, j);
                        }
                    }
                    if let std::borrow::Cow::Owned(norm_body) =
                        normalize_pg_escape_literal_bytes(&sql[body_start..body_end])
                    {
                        if out.is_empty() {
                            out.reserve(sql.len());
                        }
                        out.push_str(&sql[copied_up_to..body_start]);
                        out.push_str(&norm_body);
                        copied_up_to = body_end;
                    }
                    escape_cont = if closed {
                        EscapeContinuation::AfterClose
                    } else {
                        EscapeContinuation::None
                    };
                    i = j;
                } else if bytes[i] == b'\'' {
                    escape_cont = EscapeContinuation::None;
                    i += 1;
                    state = ScanState::PlainSingleQuote;
                } else if (bytes[i] == b'U' || bytes[i] == b'u')
                    && i + 2 < len
                    && bytes[i + 1] == b'&'
                    && bytes[i + 2] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                {
                    escape_cont = EscapeContinuation::None;
                    i += 3;
                    state = ScanState::PlainSingleQuote;
                } else if matches!(bytes[i], b'X' | b'x' | b'B' | b'b')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                {
                    escape_cont = EscapeContinuation::None;
                    i += 2;
                    state = ScanState::PlainSingleQuote;
                } else if bytes[i] == b'"' {
                    escape_cont = EscapeContinuation::None;
                    i += 1;
                    state = ScanState::DoubleQuote;
                } else if is_dash_comment_start(DbEngine::Postgres, sql, i) {
                    i += 2;
                    state = ScanState::LineComment;
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    i += 2;
                    state = ScanState::BlockComment(1);
                } else if bytes[i] == b'$'
                    && !preceded_by_ident(DbEngine::Postgres, sql, i)
                    && let Some(tag) = parse_dollar_tag(&sql[i..])
                {
                    escape_cont = EscapeContinuation::None;
                    i += tag.len();
                    dollar_tag = Some(tag.to_owned());
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    if ch == '\n' || ch == '\r' {
                        if escape_cont == EscapeContinuation::AfterClose {
                            escape_cont = EscapeContinuation::AfterNewline;
                        }
                    } else if !is_sql_whitespace(DbEngine::Postgres, ch) {
                        escape_cont = EscapeContinuation::None;
                    }
                    i += ch.len_utf8();
                }
            }
            ScanState::PlainSingleQuote => {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                        escape_cont = EscapeContinuation::PlainAfterClose;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::DoubleQuote => {
                if bytes[i] == b'"' {
                    i += 1;
                    if i < len && bytes[i] == b'"' {
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::LineComment => {
                if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    if escape_cont == EscapeContinuation::AfterClose {
                        escape_cont = EscapeContinuation::AfterNewline;
                    }
                    state = ScanState::Normal;
                }
                i += char_len_at(sql, i);
            }
            ScanState::BlockComment(depth) => {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    state = ScanState::BlockComment(depth + 1);
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    state = if depth <= 1 {
                        ScanState::Normal
                    } else {
                        ScanState::BlockComment(depth - 1)
                    };
                    i += 2;
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::SingleQuote
            | ScanState::EscapeSingleQuote
            | ScanState::BacktickQuote
            | ScanState::BracketQuote => {
                i += char_len_at(sql, i);
            }
        }
    }

    if out.is_empty() {
        std::borrow::Cow::Borrowed(sql)
    } else {
        out.push_str(&sql[copied_up_to..]);
        std::borrow::Cow::Owned(out)
    }
}

fn is_pg_disallowed_col_id(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALL"
            | "ANALYSE"
            | "ANALYZE"
            | "AND"
            | "ANY"
            | "ARRAY"
            | "AS"
            | "ASC"
            | "ASYMMETRIC"
            | "AUTHORIZATION"
            | "BINARY"
            | "BOTH"
            | "CASE"
            | "CAST"
            | "CHECK"
            | "COLLATE"
            | "COLLATION"
            | "COLUMN"
            | "CONCURRENTLY"
            | "CONSTRAINT"
            | "CREATE"
            | "CROSS"
            | "CURRENT_CATALOG"
            | "CURRENT_DATE"
            | "CURRENT_ROLE"
            | "CURRENT_SCHEMA"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "DEFAULT"
            | "DEFERRABLE"
            | "DESC"
            | "DISTINCT"
            | "DO"
            | "ELSE"
            | "END"
            | "EXCEPT"
            | "FALSE"
            | "FETCH"
            | "FOR"
            | "FOREIGN"
            | "FREEZE"
            | "FROM"
            | "FULL"
            | "GRANT"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INITIALLY"
            | "INNER"
            | "INTERSECT"
            | "INTO"
            | "IS"
            | "ISNULL"
            | "JOIN"
            | "LATERAL"
            | "LEADING"
            | "LEFT"
            | "LIKE"
            | "LIMIT"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
            | "NATURAL"
            | "NOT"
            | "NOTNULL"
            | "NULL"
            | "OFFSET"
            | "ON"
            | "ONLY"
            | "OR"
            | "ORDER"
            | "OUTER"
            | "OVERLAPS"
            | "PLACING"
            | "PRIMARY"
            | "REFERENCES"
            | "RETURNING"
            | "RIGHT"
            | "SELECT"
            | "SESSION_USER"
            | "SIMILAR"
            | "SOME"
            | "SYMMETRIC"
            | "SYSTEM_USER"
            | "TABLE"
            | "TABLESAMPLE"
            | "THEN"
            | "TO"
            | "TRAILING"
            | "TRUE"
            | "UNION"
            | "UNIQUE"
            | "USER"
            | "USING"
            | "VARIADIC"
            | "VERBOSE"
            | "WHEN"
            | "WHERE"
            | "WINDOW"
            | "WITH"
    )
}

fn pg_parse_statement_sql(stmt_sql: &str) -> Result<(), ParserError> {
    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect).try_with_sql(stmt_sql)?;
    while parser.consume_token(&Token::SemiColon) {}
    if parser.peek_keyword(Keyword::TABLE) {
        let table_tok = parser.next_token();
        let only = parser.parse_keyword(Keyword::ONLY);
        let only_paren = only && parser.consume_token(&Token::LParen);
        let target_tok = parser.peek_token();
        let name = parser.parse_object_name(false)?;
        if !(1..=3).contains(&name.0.len()) {
            return parser.expected("table name", target_tok);
        }
        for (idx, part) in name.0.iter().enumerate() {
            let Some(ident) = part.as_ident() else {
                return parser.expected("table name", target_tok);
            };
            if ident.value.is_empty()
                || (idx == 0 && ident.quote_style.is_none() && is_pg_disallowed_col_id(&ident.value))
            {
                return parser.expected("table name", target_tok);
            }
        }
        if only_paren {
            parser.expect_token(&Token::RParen)?;
        } else if !only {
            let _has_star = parser.consume_token(&Token::Mul);
        }
        let rest_idx = parser.index();
        let all_tokens = parser.into_tokens();
        let rest = all_tokens.get(rest_idx..).unwrap_or(&[]);

        let mut normalized_tokens = Vec::with_capacity(rest.len() + 4);
        normalized_tokens.push(table_tok);
        normalized_tokens.push(TokenWithSpan::wrap(Token::Whitespace(Whitespace::Space)));
        normalized_tokens.push(TokenWithSpan::wrap(Token::Word(Word {
            value: "t".to_owned(),
            quote_style: Some('"'),
            keyword: Keyword::NoKeyword,
        })));
        normalized_tokens.push(TokenWithSpan::wrap(Token::Whitespace(Whitespace::Space)));
        normalized_tokens.extend_from_slice(rest);

        let mut query_parser = Parser::new(&dialect).with_tokens_with_locations(normalized_tokens);
        query_parser.parse_query()?;
        while query_parser.consume_token(&Token::SemiColon) {}
        if query_parser.peek_token_ref().token != Token::EOF {
            return query_parser.expected_ref("end of statement", query_parser.peek_token_ref());
        }
        Ok(())
    } else {
        parser.parse_statements().map(|_| ())
    }
}

fn pg_parse_statement_in_scs(stmt_sql: &str, scs: bool) -> Result<(), ParserError> {
    if scs {
        let normalized = pg_normalize_byte_escapes_for_parser(stmt_sql);
        pg_parse_statement_sql(normalized.as_ref())
    } else {
        let legacy = pg_normalize_legacy_escape_strings(stmt_sql);
        let normalized = pg_normalize_byte_escapes_for_parser(legacy.as_ref());
        pg_parse_statement_sql(normalized.as_ref())
    }
}

fn is_sqlparser_eof_error(err: &ParserError) -> bool {
    match err {
        ParserError::ParserError(msg) => {
            msg.ends_with("found: EOF")
                || msg == "Empty input when parsing identifier"
                || msg == "Trailing period in identifier"
        }
        ParserError::TokenizerError(msg) => {
            msg.contains("Unexpected EOF") || msg.contains("before EOF")
        }
        ParserError::RecursionLimitExceeded => false,
    }
}

pub(super) fn pg_statement_parses_in_scs(stmt_sql: &str, scs: bool) -> bool {
    pg_parse_statement_in_scs(stmt_sql, scs).is_ok()
}

pub(super) fn pg_closed_tail_parses_in_scs(stmt_sql: &str, scs: bool) -> bool {
    match pg_parse_statement_in_scs(stmt_sql, scs) {
        Ok(()) => true,
        Err(err) => is_sqlparser_eof_error(&err),
    }
}

