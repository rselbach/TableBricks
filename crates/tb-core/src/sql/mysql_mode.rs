use super::*;

use sqlparser::dialect::MySqlDialect;
use sqlparser::parser::Parser;

pub(crate) fn mysql_stmt_may_touch_sql_mode_text(stmt_sql: &str) -> bool {
    contains_ascii_ci(stmt_sql, "sql_mode")
        || contains_ascii_ci(stmt_sql, "execute")
        || contains_ascii_ci(stmt_sql, "call")
}

pub(super) fn skip_mysql_ws_and_comments_idx(sql: &str, mut i: usize) -> usize {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    while i < len {
        let ch = sql[i..].chars().next().unwrap_or('\0');
        if is_sql_whitespace(DbEngine::Mysql, ch) {
            i += ch.len_utf8();
        } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if bytes[i] == b'#' {
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            if sql[i..].starts_with("/*!") || sql[i..].starts_with("/*M!") {
                break;
            }
            i += 2;
            while i < len {
                if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += char_len_at(sql, i);
            }
        } else {
            break;
        }
    }
    i
}

pub(crate) fn strip_mariadb_set_statement_prefix(sql: &str, mode: MysqlQuoteMode) -> Option<&str> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = skip_mysql_ws_and_comments_idx(sql, 0);
    let read_word = |pos: usize| -> Option<(&str, usize)> {
        let ch = sql[pos..].chars().next()?;
        if !is_ident_start_for_engine(DbEngine::Mysql, ch) {
            return None;
        }
        let mut end = pos + ch.len_utf8();
        while end < len {
            let nc = sql[end..].chars().next().unwrap_or('\0');
            if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                break;
            }
            end += nc.len_utf8();
        }
        Some((&sql[pos..end], end))
    };

    let (w1, next1) = read_word(i)?;
    if !w1.eq_ignore_ascii_case("SET") {
        return None;
    }
    i = skip_mysql_ws_and_comments_idx(sql, next1);
    let (w2, next2) = read_word(i)?;
    if !w2.eq_ignore_ascii_case("STATEMENT") {
        return None;
    }
    i = next2;

    let allow_sq_bs = mode.allow_single_quote_backslash();
    let allow_dq_bs = mode.allow_double_quote_backslash();
    let allow_brackets = mode.allow_bracket_quotes();
    let mut paren_depth = 0usize;

    while i < len {
        let ch = sql[i..].chars().next().unwrap_or('\0');
        if is_sql_whitespace(DbEngine::Mysql, ch) {
            i += ch.len_utf8();
        } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if bytes[i] == b'#' {
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i < len {
                if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += char_len_at(sql, i);
            }
        } else if bytes[i] == b'\'' {
            i = skip_quoted_bytes(sql, i, b'\'', allow_sq_bs);
        } else if bytes[i] == b'"' {
            i = skip_quoted_bytes(sql, i, b'"', allow_dq_bs);
        } else if bytes[i] == b'`' {
            i = skip_quoted_bytes(sql, i, b'`', false);
        } else if allow_brackets && bytes[i] == b'[' {
            i = read_bracket_raw(sql, i, true).0;
        } else if bytes[i] == b'(' {
            paren_depth += 1;
            i += 1;
        } else if bytes[i] == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
        } else if is_ident_start_for_engine(DbEngine::Mysql, ch) {
            let word_start = i;
            i += ch.len_utf8();
            while i < len {
                let nc = sql[i..].chars().next().unwrap_or('\0');
                if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                    break;
                }
                i += nc.len_utf8();
            }
            if paren_depth == 0 && sql[word_start..i].eq_ignore_ascii_case("FOR") {
                let rest = trim_sql_whitespace_for_engine(DbEngine::Mysql, &sql[i..]);
                return (!rest.is_empty()).then_some(rest);
            }
        } else {
            i += ch.len_utf8();
        }
    }
    None
}

pub(crate) fn strip_all_mariadb_set_statement_prefixes(sql: &str, mode: MysqlQuoteMode) -> Option<&str> {
    let mut cur = strip_mariadb_set_statement_prefix(sql, mode)?;
    while let Some(next) = strip_mariadb_set_statement_prefix(cur, mode) {
        cur = next;
    }
    Some(cur)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MysqlFlavor {
    Mysql,
    MariaDb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MysqlServerVersion {
    pub flavor: MysqlFlavor,
    /// `major * 10_000 + minor * 100 + patch`, e.g. `8.4.0` => `80_400`, `11.4.2` => `110_402`.
    pub version_id: u32,
}

impl MysqlServerVersion {
    /// Parses a raw MySQL `VERSION()` or concise `"MySQL 8.4.0"` / `"MariaDB 11.4.2"` string.
    pub fn from_version_str(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let flavor = if lower.contains("mariadb") {
            MysqlFlavor::MariaDb
        } else {
            MysqlFlavor::Mysql
        };
        let after_label = trimmed
            .strip_prefix("MySQL ")
            .or_else(|| trimmed.strip_prefix("mysql "))
            .or_else(|| trimmed.strip_prefix("MariaDB "))
            .or_else(|| trimmed.strip_prefix("mariadb "))
            .unwrap_or(trimmed)
            .trim_start();
        let token = after_label.split_whitespace().next().unwrap_or(after_label);
        let token = if flavor == MysqlFlavor::MariaDb {
            token.strip_prefix("5.5.5-").unwrap_or(token)
        } else {
            token
        };
        let ver = token.split('-').next().unwrap_or(token).trim();
        let mut parts = ver.split('.');
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = parts.next()?.parse().ok()?;
        let patch_str = parts.next().unwrap_or("0");
        let patch_digits: String = patch_str.chars().take_while(char::is_ascii_digit).collect();
        let patch: u32 = if patch_digits.is_empty() {
            0
        } else {
            patch_digits.parse().ok()?
        };
        if major >= 100 || minor >= 100 || patch >= 100 {
            return None;
        }
        Some(Self {
            flavor,
            version_id: major * 10_000 + minor * 100 + patch,
        })
    }

    pub(crate) const fn executes_comment(self, mariadb_only: bool, gate_version: Option<u32>) -> bool {
        if mariadb_only {
            return matches!(self.flavor, MysqlFlavor::MariaDb)
                && match gate_version {
                    None => true,
                    Some(v) => v <= self.version_id,
                };
        }
        match gate_version {
            None => true,
            Some(v) => match self.flavor {
                MysqlFlavor::Mysql => v <= self.version_id,
                MysqlFlavor::MariaDb => (v < 50_700 || v > 99_999) && v <= self.version_id,
            },
        }
    }

    pub(crate) const fn executes_comment_with_wsrep(
        self,
        mariadb_only: bool,
        gate_version: Option<u32>,
        mariadb_wsrep: bool,
    ) -> bool {
        if self.executes_comment(mariadb_only, gate_version) {
            return true;
        }
        mariadb_wsrep
            && matches!(self.flavor, MysqlFlavor::MariaDb)
            && matches!(gate_version, Some(99_997))
    }

    pub(crate) const fn version_lexer(self) -> MysqlVersionLexer {
        match self.flavor {
            MysqlFlavor::MariaDb => MysqlVersionLexer::MariaDb,
            MysqlFlavor::Mysql if self.version_id >= 80_100 => MysqlVersionLexer::Mysql6DigitWithWs,
            MysqlFlavor::Mysql => MysqlVersionLexer::Mysql5Digit,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MysqlVersionLexer {
    /// MySQL < 8.1.0 (e.g., 5.7, 8.0): consumes 5 digits iff at least 5 digits follow `/*!`.
    Mysql5Digit,
    /// MySQL >= 8.1.0 (e.g., 8.4, 9.x): consumes 6 digits iff followed by MySQL whitespace;
    /// otherwise consumes 5 digits iff at least 5 digits follow `/*!`.
    Mysql6DigitWithWs,
    /// MariaDB: consumes 6 digits iff at least 6 digits follow `/*!` or `/*M!`, else 5 digits.
    MariaDb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MysqlExecCommentHeader {
    pub prefix_len: usize,
    pub mariadb_only: bool,
    pub gate_version: Option<u32>,
}

impl MysqlExecCommentHeader {
    pub(crate) const fn is_conditional(self) -> bool {
        self.mariadb_only || self.gate_version.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MysqlCommentPolicy {
    Server {
        version: MysqlServerVersion,
        mariadb_wsrep: bool,
    },
    UnconditionalOnly,
    UnwrapAll,
}

impl MysqlCommentPolicy {
    pub(crate) const fn server(version: MysqlServerVersion) -> Self {
        Self::Server {
            version,
            mariadb_wsrep: false,
        }
    }

    pub(crate) const fn server_wsrep(version: MysqlServerVersion) -> Self {
        Self::Server {
            version,
            mariadb_wsrep: true,
        }
    }

    pub(crate) const fn apply_to_mode(self, mode: MysqlQuoteMode) -> MysqlQuoteMode {
        match self {
            Self::Server { version, .. } => mode.with_server_version(Some(version)),
            Self::UnconditionalOnly | Self::UnwrapAll => mode,
        }
    }

    pub(crate) const fn should_unwrap(self, header: MysqlExecCommentHeader) -> bool {
        match self {
            Self::Server {
                version,
                mariadb_wsrep,
            } => version.executes_comment_with_wsrep(
                header.mariadb_only,
                header.gate_version,
                mariadb_wsrep,
            ),
            Self::UnconditionalOnly => !header.is_conditional(),
            Self::UnwrapAll => true,
        }
    }

    pub(crate) const fn unwrap_prefix_len(self, header: MysqlExecCommentHeader) -> usize {
        if let Self::Server {
            version,
            mariadb_wsrep: true,
        } = self
            && matches!(version.flavor, MysqlFlavor::MariaDb)
            && matches!(header.gate_version, Some(99_997))
            && !version.executes_comment(header.mariadb_only, header.gate_version)
        {
            return (if header.mariadb_only { 4 } else { 3 }) + 5;
        }
        header.prefix_len
    }

    pub(crate) const fn lexer(self) -> MysqlVersionLexer {
        match self {
            Self::Server { version, .. } => version.version_lexer(),
            Self::UnconditionalOnly => MysqlVersionLexer::Mysql6DigitWithWs,
            Self::UnwrapAll => MysqlVersionLexer::MariaDb,
        }
    }

    pub(crate) const fn inactive_comment_allows_nested(self, header: MysqlExecCommentHeader) -> bool {
        if header.gate_version.is_none() {
            return false;
        }
        match self {
            Self::Server { version, .. } => match version.flavor {
                MysqlFlavor::Mysql => !header.mariadb_only,
                MysqlFlavor::MariaDb => true,
            },
            Self::UnconditionalOnly => !header.mariadb_only,
            Self::UnwrapAll => false,
        }
    }
}

pub(crate) fn mysql_policies_for_known_server(
    sql: &str,
    sv: MysqlServerVersion,
) -> Vec<MysqlCommentPolicy> {
    let base = MysqlCommentPolicy::server(sv);
    if matches!(sv.flavor, MysqlFlavor::MariaDb) && sql.contains("99997") {
        vec![base, MysqlCommentPolicy::server_wsrep(sv)]
    } else {
        vec![base]
    }
}

/// Skips an inactive MySQL/MariaDB executable comment body starting after its header prefix
/// (`/*!...` or `/*M!...`), returning the byte index immediately after the closing `*/`
/// (or `sql.len()` if unclosed). When `allow_nested_level` is `true`, permits one nested
/// `/* ... */` block matching MySQL's `consume_comment(..., 1)` lexer rule.
pub(crate) fn skip_mysql_block_comment_body(
    sql: &str,
    body_start: usize,
    allow_nested_level: bool,
) -> usize {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = body_start;
    let mut in_nested = false;
    while i < len {
        if allow_nested_level && !in_nested && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            in_nested = true;
            i += 2;
        } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
            i += 2;
            if in_nested {
                in_nested = false;
            } else {
                return i;
            }
        } else {
            i += char_len_at(sql, i);
        }
    }
    len
}

fn blank_sql_slice_preserving_newlines(slice: &str, out: &mut String) {
    for ch in slice.chars() {
        out.push(if ch == '\n' { '\n' } else { ' ' });
    }
}

pub(crate) fn parse_mysql_exec_comment_header(
    slice: &str,
    lexer: MysqlVersionLexer,
) -> Option<MysqlExecCommentHeader> {
    let (base, mariadb_only) = if slice.starts_with("/*!") {
        (3usize, false)
    } else if slice.starts_with("/*M!") {
        (4usize, true)
    } else {
        return None;
    };
    let digits = slice[base..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    let consumed = match lexer {
        MysqlVersionLexer::Mysql5Digit => {
            if digits >= 5 {
                5
            } else {
                0
            }
        }
        MysqlVersionLexer::Mysql6DigitWithWs => {
            if digits == 6
                && slice[base + 6..]
                    .chars()
                    .next()
                    .is_some_and(|c| is_sql_whitespace(DbEngine::Mysql, c))
            {
                6
            } else if digits >= 5 {
                5
            } else {
                0
            }
        }
        MysqlVersionLexer::MariaDb => {
            if digits >= 6 {
                6
            } else if digits == 5 {
                5
            } else {
                0
            }
        }
    };
    let gate_version = (consumed > 0)
        .then(|| slice[base..base + consumed].parse::<u32>().ok())
        .flatten();
    Some(MysqlExecCommentHeader {
        prefix_len: base + consumed,
        mariadb_only,
        gate_version,
    })
}

pub(super) fn mysql_executable_comment_prefix_len(slice: &str) -> Option<usize> {
    parse_mysql_exec_comment_header(slice, MysqlVersionLexer::MariaDb).map(|h| h.prefix_len)
}

pub(crate) struct PlausibleMysqlPolicies {
    pub policies: Vec<MysqlCommentPolicy>,
    pub budget_exhausted: bool,
}

const MAX_PLAUSIBLE_VERSION_GATES: usize = 8;

struct VersionSpaceResult {
    visited: Vec<(MysqlServerVersion, bool)>,
    saw_exec_comment: bool,
    budget_exhausted: bool,
}

fn explore_version_space(
    sql: &str,
    mode: MysqlQuoteMode,
    seed: MysqlServerVersion,
    min_ver: u32,
    max_ver: u32,
) -> VersionSpaceResult {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut visited = Vec::new();
    let mut queue = VecDeque::from([(seed, false)]);
    let mut discovered_versions = vec![seed.version_id];
    let mut saw_wsrep_gate = false;
    let mut saw_exec_comment = false;
    let mut budget_exhausted = false;

    while let Some((sv, mariadb_wsrep)) = queue.pop_front() {
        visited.push((sv, mariadb_wsrep));
        let policy = MysqlCommentPolicy::Server {
            version: sv,
            mariadb_wsrep,
        };
        let space_mode = policy.apply_to_mode(mode);
        let allow_sq_backslash = space_mode.allow_single_quote_backslash();
        let allow_dq_backslash = space_mode.allow_double_quote_backslash();
        let allow_brackets = space_mode.allow_bracket_quotes();
        let lexer = policy.lexer();

        let mut i = 0usize;
        let mut state = ScanState::Normal;
        let mut mysql_exec_depth = 0usize;

        while i < len {
            match state {
                ScanState::Normal => {
                    if bytes[i] == b'\'' {
                        i += 1;
                        state = ScanState::SingleQuote;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        state = ScanState::DoubleQuote;
                    } else if bytes[i] == b'`' {
                        i += 1;
                        state = ScanState::BacktickQuote;
                    } else if allow_brackets && bytes[i] == b'[' {
                        i += 1;
                        state = ScanState::BracketQuote;
                    } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
                        i += 2;
                        state = ScanState::LineComment;
                    } else if bytes[i] == b'#' {
                        i += 1;
                        state = ScanState::LineComment;
                    } else if mysql_exec_depth > 0 && i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        mysql_exec_depth -= 1;
                    } else if let Some(header) = parse_mysql_exec_comment_header(&sql[i..], lexer) {
                        saw_exec_comment = true;
                        if matches!(sv.flavor, MysqlFlavor::MariaDb)
                            && header.gate_version == Some(99_997)
                            && !sv.executes_comment(header.mariadb_only, header.gate_version)
                            && !saw_wsrep_gate
                        {
                            saw_wsrep_gate = true;
                            for &ver in &discovered_versions {
                                queue.push_back((
                                    MysqlServerVersion {
                                        flavor: sv.flavor,
                                        version_id: ver,
                                    },
                                    true,
                                ));
                            }
                        }
                        let applicable = match sv.flavor {
                            MysqlFlavor::Mysql => !header.mariadb_only,
                            MysqlFlavor::MariaDb => {
                                header.mariadb_only
                                    || !header.gate_version.is_some_and(|v| (50_700..=99_999).contains(&v))
                            }
                        };
                        if applicable
                            && let Some(v) = header.gate_version
                            && v > min_ver
                            && v <= max_ver
                            && !discovered_versions.contains(&v)
                        {
                            if discovered_versions.len() <= MAX_PLAUSIBLE_VERSION_GATES {
                                discovered_versions.push(v);
                                let next_sv = MysqlServerVersion {
                                    flavor: sv.flavor,
                                    version_id: v,
                                };
                                queue.push_back((next_sv, false));
                                if saw_wsrep_gate {
                                    queue.push_back((next_sv, true));
                                }
                            } else {
                                budget_exhausted = true;
                            }
                        }
                        if policy.should_unwrap(header) {
                            i += policy.unwrap_prefix_len(header);
                            mysql_exec_depth += 1;
                        } else {
                            i = skip_mysql_block_comment_body(
                                sql,
                                i + header.prefix_len,
                                policy.inactive_comment_allows_nested(header),
                            );
                        }
                    } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        i += 2;
                        state = ScanState::BlockComment(1);
                    } else {
                        i += char_len_at(sql, i);
                    }
                }
                ScanState::SingleQuote => {
                    if allow_sq_backslash && bytes[i] == b'\\' {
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
                ScanState::DoubleQuote => {
                    if allow_dq_backslash && bytes[i] == b'\\' {
                        i += 1;
                        if i < len {
                            i += char_len_at(sql, i);
                        }
                    } else if bytes[i] == b'"' {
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
                ScanState::BacktickQuote => {
                    if bytes[i] == b'`' {
                        i += 1;
                        if i < len && bytes[i] == b'`' {
                            i += 1;
                        } else {
                            state = ScanState::Normal;
                        }
                    } else {
                        i += char_len_at(sql, i);
                    }
                }
                ScanState::BracketQuote => {
                    if bytes[i] == b']' {
                        i += 1;
                        if i < len && bytes[i] == b']' {
                            i += 1;
                        } else {
                            state = ScanState::Normal;
                        }
                    } else {
                        i += char_len_at(sql, i);
                    }
                }
                ScanState::LineComment => {
                    if bytes[i] == b'\n' {
                        state = ScanState::Normal;
                    }
                    i += char_len_at(sql, i);
                }
                ScanState::BlockComment(_) => {
                    if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        state = ScanState::Normal;
                    } else {
                        i += char_len_at(sql, i);
                    }
                }
                ScanState::EscapeSingleQuote | ScanState::PlainSingleQuote => {
                    i += char_len_at(sql, i);
                }
            }
        }
    }

    VersionSpaceResult {
        visited,
        saw_exec_comment,
        budget_exhausted,
    }
}

pub(crate) fn plausible_mysql_comment_policies(
    sql: &str,
    mode: MysqlQuoteMode,
    known_server: Option<MysqlServerVersion>,
) -> PlausibleMysqlPolicies {
    if !sql.contains("/*!") && !sql.contains("/*M!") {
        return PlausibleMysqlPolicies {
            policies: known_server.map_or_else(
                || vec![MysqlCommentPolicy::UnconditionalOnly],
                |sv| mysql_policies_for_known_server(sql, sv),
            ),
            budget_exhausted: false,
        };
    }

    let mut s1 = explore_version_space(
        sql,
        mode,
        MysqlServerVersion {
            flavor: MysqlFlavor::Mysql,
            version_id: 0,
        },
        0,
        80_099,
    );
    let mut s2 = explore_version_space(
        sql,
        mode,
        MysqlServerVersion {
            flavor: MysqlFlavor::Mysql,
            version_id: 80_100,
        },
        80_100,
        999_999,
    );
    let mut s3 = explore_version_space(
        sql,
        mode,
        MysqlServerVersion {
            flavor: MysqlFlavor::MariaDb,
            version_id: 0,
        },
        0,
        999_999,
    );

    if !s1.saw_exec_comment && !s2.saw_exec_comment && !s3.saw_exec_comment {
        return PlausibleMysqlPolicies {
            policies: known_server.map_or_else(
                || vec![MysqlCommentPolicy::UnconditionalOnly],
                |sv| mysql_policies_for_known_server(sql, sv),
            ),
            budget_exhausted: false,
        };
    }

    s1.visited
        .sort_unstable_by_key(|(sv, wsrep)| (sv.version_id, *wsrep));
    s2.visited
        .sort_unstable_by_key(|(sv, wsrep)| (sv.version_id, *wsrep));
    s3.visited
        .sort_unstable_by_key(|(sv, wsrep)| (sv.version_id, *wsrep));

    let mut out = Vec::new();
    let mut push_unique = |policy: MysqlCommentPolicy| {
        if !out.contains(&policy) {
            out.push(policy);
        }
    };
    if let Some(sv) = known_server {
        for policy in mysql_policies_for_known_server(sql, sv) {
            push_unique(policy);
        }
    }
    for (version, mariadb_wsrep) in s1.visited.into_iter().chain(s2.visited).chain(s3.visited) {
        push_unique(MysqlCommentPolicy::Server {
            version,
            mariadb_wsrep,
        });
    }
    PlausibleMysqlPolicies {
        policies: out,
        budget_exhausted: s1.budget_exhausted || s2.budget_exhausted || s3.budget_exhausted,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MysqlQuoteMode {
    pub ansi_quotes: bool,
    pub no_backslash_escapes: bool,
    pub mssql_quotes: bool,
    pub server_version: Option<MysqlServerVersion>,
}

impl MysqlQuoteMode {
    pub const DEFAULT: Self = Self {
        ansi_quotes: false,
        no_backslash_escapes: false,
        mssql_quotes: false,
        server_version: None,
    };
    pub const ANSI_QUOTES: Self = Self {
        ansi_quotes: true,
        no_backslash_escapes: false,
        mssql_quotes: false,
        server_version: None,
    };
    pub const NO_BACKSLASH_ESCAPES: Self = Self {
        ansi_quotes: false,
        no_backslash_escapes: true,
        mssql_quotes: false,
        server_version: None,
    };
    pub const ANSI_AND_NO_BACKSLASH: Self = Self {
        ansi_quotes: true,
        no_backslash_escapes: true,
        mssql_quotes: false,
        server_version: None,
    };
    pub const MSSQL: Self = Self {
        ansi_quotes: true,
        no_backslash_escapes: false,
        mssql_quotes: true,
        server_version: None,
    };
    pub const MSSQL_AND_NO_BACKSLASH: Self = Self {
        ansi_quotes: true,
        no_backslash_escapes: true,
        mssql_quotes: true,
        server_version: None,
    };

    /// Attaches an optional MySQL/MariaDB server version for conditional comment resolution.
    pub const fn with_server_version(mut self, server_version: Option<MysqlServerVersion>) -> Self {
        self.server_version = server_version;
        self
    }

    pub(crate) const fn quote_flags_eq(self, other: Self) -> bool {
        self.ansi_quotes == other.ansi_quotes
            && self.no_backslash_escapes == other.no_backslash_escapes
            && self.mssql_quotes == other.mssql_quotes
    }

    /// Parses MySQL's `@@SESSION.sql_mode` string for quoting-relevant flags.
    pub fn from_sql_mode(sql_mode: &str) -> Self {
        let mut mode = Self::DEFAULT;
        for token in sql_mode.split(',').map(str::trim) {
            if token.eq_ignore_ascii_case("ANSI_QUOTES")
                || token.eq_ignore_ascii_case("ANSI")
                || token.eq_ignore_ascii_case("MSSQL")
                || token.eq_ignore_ascii_case("POSTGRESQL")
                || token.eq_ignore_ascii_case("ORACLE")
                || token.eq_ignore_ascii_case("DB2")
                || token.eq_ignore_ascii_case("MAXDB")
            {
                mode.ansi_quotes = true;
            }
            if token.eq_ignore_ascii_case("MSSQL") {
                mode.mssql_quotes = true;
            }
            if token.eq_ignore_ascii_case("NO_BACKSLASH_ESCAPES") {
                mode.no_backslash_escapes = true;
            }
        }
        mode
    }

    pub(crate) const fn to_bits(self) -> u8 {
        (self.ansi_quotes as u8)
            | ((self.no_backslash_escapes as u8) << 1)
            | ((self.mssql_quotes as u8) << 2)
    }

    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self {
            ansi_quotes: (bits & 1) != 0,
            no_backslash_escapes: (bits & 2) != 0,
            mssql_quotes: (bits & 4) != 0,
            server_version: None,
        }
    }

    pub(crate) fn as_sql_mode_string(self) -> &'static str {
        match (self.ansi_quotes, self.no_backslash_escapes, self.mssql_quotes) {
            (false, false, _) => "",
            (true, false, false) => "ANSI_QUOTES",
            (false, true, _) => "NO_BACKSLASH_ESCAPES",
            (true, true, false) => "ANSI_QUOTES,NO_BACKSLASH_ESCAPES",
            (true, false, true) => "ANSI_QUOTES,MSSQL",
            (true, true, true) => "ANSI_QUOTES,NO_BACKSLASH_ESCAPES,MSSQL",
        }
    }

    pub(crate) const fn allow_single_quote_backslash(self) -> bool {
        !self.no_backslash_escapes
    }

    pub(crate) const fn allow_double_quote_backslash(self) -> bool {
        !self.ansi_quotes && !self.no_backslash_escapes
    }

    pub(crate) const fn allow_bracket_quotes(self) -> bool {
        self.mssql_quotes
            && !matches!(
                self.server_version,
                Some(sv) if matches!(sv.flavor, MysqlFlavor::Mysql)
            )
    }
}

pub(crate) fn unwrap_mysql_executable_comments_with_mode(
    sql: &str,
    mode: MysqlQuoteMode,
) -> (String, bool) {
    let policy = mode
        .server_version
        .map_or(MysqlCommentPolicy::UnwrapAll, MysqlCommentPolicy::server);
    let (out, ended_in_quote, _) = unwrap_mysql_executable_comments_with_policy(sql, mode, policy);
    (out, ended_in_quote)
}

pub(crate) fn unwrap_mysql_executable_comments_with_policy(
    sql: &str,
    mode: MysqlQuoteMode,
    policy: MysqlCommentPolicy,
) -> (String, bool, bool) {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let mut mysql_exec_depth = 0usize;
    let mut saw_conditional = false;
    let effective_mode = policy.apply_to_mode(mode);
    let allow_sq_backslash = effective_mode.allow_single_quote_backslash();
    let allow_dq_backslash = effective_mode.allow_double_quote_backslash();
    let allow_brackets = effective_mode.allow_bracket_quotes();
    let lexer = policy.lexer();

    while i < len {
        match state {
            ScanState::Normal => {
                if bytes[i] == b'\'' {
                    out.push('\'');
                    i += 1;
                    state = ScanState::SingleQuote;
                } else if bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    state = ScanState::DoubleQuote;
                } else if bytes[i] == b'`' {
                    out.push('`');
                    i += 1;
                    state = ScanState::BacktickQuote;
                } else if allow_brackets && bytes[i] == b'[' {
                    out.push('[');
                    i += 1;
                    state = ScanState::BracketQuote;
                } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
                    out.push_str("--");
                    i += 2;
                    state = ScanState::LineComment;
                } else if bytes[i] == b'#' {
                    out.push('#');
                    i += 1;
                    state = ScanState::LineComment;
                } else if mysql_exec_depth > 0 && i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    out.push_str("  ");
                    i += 2;
                    mysql_exec_depth -= 1;
                } else if let Some(header) = parse_mysql_exec_comment_header(&sql[i..], lexer) {
                    if header.is_conditional() {
                        saw_conditional = true;
                    }
                    if policy.should_unwrap(header) {
                        let skip = policy.unwrap_prefix_len(header);
                        for _ in 0..skip {
                            out.push(' ');
                        }
                        i += skip;
                        mysql_exec_depth += 1;
                    } else {
                        let end = skip_mysql_block_comment_body(
                            sql,
                            i + header.prefix_len,
                            policy.inactive_comment_allows_nested(header),
                        );
                        blank_sql_slice_preserving_newlines(&sql[i..end], &mut out);
                        i = end;
                    }
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    out.push_str("/*");
                    i += 2;
                    state = ScanState::BlockComment(1);
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::SingleQuote => {
                if allow_sq_backslash && bytes[i] == b'\\' {
                    out.push('\\');
                    i += 1;
                    if i < len {
                        let ch = sql[i..].chars().next().unwrap_or('\0');
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                } else if bytes[i] == b'\'' {
                    out.push('\'');
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        out.push('\'');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::DoubleQuote => {
                if allow_dq_backslash && bytes[i] == b'\\' {
                    out.push('\\');
                    i += 1;
                    if i < len {
                        let ch = sql[i..].chars().next().unwrap_or('\0');
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                } else if bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    if i < len && bytes[i] == b'"' {
                        out.push('"');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::BacktickQuote => {
                if bytes[i] == b'`' {
                    out.push('`');
                    i += 1;
                    if i < len && bytes[i] == b'`' {
                        out.push('`');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::LineComment => {
                let ch = sql[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
                if ch == '\n' {
                    state = ScanState::Normal;
                }
            }
            ScanState::BlockComment(_) => {
                if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    out.push_str("*/");
                    i += 2;
                    state = ScanState::Normal;
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::BracketQuote => {
                if bytes[i] == b']' {
                    out.push(']');
                    i += 1;
                    if i < len && bytes[i] == b']' {
                        out.push(']');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::EscapeSingleQuote | ScanState::PlainSingleQuote => {
                let ch = sql[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    (
        out,
        matches!(
            state,
            ScanState::SingleQuote
                | ScanState::PlainSingleQuote
                | ScanState::DoubleQuote
                | ScanState::BacktickQuote
                | ScanState::BracketQuote
        ),
        saw_conditional,
    )
}

pub(crate) fn is_closed_mysql_string_literal(
    sql: &str,
    quote_pos: usize,
    mode: MysqlQuoteMode,
) -> bool {
    let bytes = sql.as_bytes();
    let Some(&quote) = bytes.get(quote_pos) else {
        return false;
    };
    let allow_backslash = match quote {
        b'\'' => mode.allow_single_quote_backslash(),
        b'"' if !mode.ansi_quotes => mode.allow_double_quote_backslash(),
        _ => return false,
    };
    read_quoted_raw(sql, quote_pos, quote, allow_backslash).2
}

pub(crate) fn mysql_normalize_for_parser(sql: &str, mode: MysqlQuoteMode) -> String {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut state = ScanState::Normal;

    while i < len {
        match state {
            ScanState::Normal => {
                if bytes[i] == b'\'' {
                    out.push('\'');
                    i += 1;
                    state = ScanState::SingleQuote;
                } else if bytes[i] == b'"' {
                    out.push(if mode.ansi_quotes { '`' } else { '"' });
                    i += 1;
                    state = ScanState::DoubleQuote;
                } else if bytes[i] == b'`' {
                    out.push('`');
                    i += 1;
                    state = ScanState::BacktickQuote;
                } else if mode.allow_bracket_quotes() && bytes[i] == b'[' {
                    let (next_i, ident, closed) = read_bracket_raw(sql, i, true);
                    if closed {
                        out.push('`');
                        for c in ident.chars() {
                            if c == '`' {
                                out.push_str("``");
                            } else {
                                out.push(c);
                            }
                        }
                        out.push('`');
                        i = next_i;
                    } else {
                        out.push_str(&sql[i..]);
                        i = len;
                    }
                } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
                    out.push_str("  ");
                    i += 2;
                    state = ScanState::LineComment;
                } else if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
                    // Split non-comment `--` (e.g., `--\u{00a0}`, `---\u{00a0}`, `--1`) into `- `
                    // advancing by 1 byte so sqlparser never treats Unicode whitespace after `--`
                    // as a line comment while `--- ` still starts a comment at the second `-`.
                    out.push_str("- ");
                    i += 1;
                } else if bytes[i] == b'#' {
                    out.push(' ');
                    i += 1;
                    state = ScanState::LineComment;
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    out.push_str("/*");
                    i += 2;
                    state = ScanState::BlockComment(1);
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::SingleQuote => {
                if bytes[i] == b'\\' {
                    if mode.no_backslash_escapes {
                        out.push_str("\\\\");
                        i += 1;
                    } else {
                        out.push('\\');
                        i += 1;
                        if i < len {
                            let ch = sql[i..].chars().next().unwrap_or('\0');
                            out.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                } else if bytes[i] == b'\'' {
                    out.push('\'');
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        out.push('\'');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::DoubleQuote => {
                if mode.ansi_quotes {
                    if bytes[i] == b'"' {
                        if i + 1 < len && bytes[i + 1] == b'"' {
                            out.push('"');
                            i += 2;
                        } else {
                            out.push('`');
                            i += 1;
                            state = ScanState::Normal;
                        }
                    } else if bytes[i] == b'`' {
                        out.push_str("``");
                        i += 1;
                    } else {
                        let ch = sql[i..].chars().next().unwrap_or('\0');
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                } else if bytes[i] == b'\\' {
                    if mode.no_backslash_escapes {
                        out.push_str("\\\\");
                        i += 1;
                    } else {
                        out.push('\\');
                        i += 1;
                        if i < len {
                            let ch = sql[i..].chars().next().unwrap_or('\0');
                            out.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                } else if bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    if i < len && bytes[i] == b'"' {
                        out.push('"');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::BacktickQuote => {
                if bytes[i] == b'`' {
                    out.push('`');
                    i += 1;
                    if i < len && bytes[i] == b'`' {
                        out.push('`');
                        i += 1;
                    } else {
                        state = ScanState::Normal;
                    }
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::LineComment => {
                let ch = sql[i..].chars().next().unwrap_or('\0');
                if ch == '\n' {
                    out.push('\n');
                    state = ScanState::Normal;
                } else {
                    out.push(' ');
                }
                i += ch.len_utf8();
            }
            ScanState::BlockComment(_) => {
                if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    out.push_str("*/");
                    i += 2;
                    state = ScanState::Normal;
                } else {
                    let ch = sql[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            ScanState::EscapeSingleQuote | ScanState::PlainSingleQuote | ScanState::BracketQuote => {
                let ch = sql[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SetModeTok {
    Word(String),
    Str(String),
    Backtick(String),
    DoubleAt,
    At,
    Colon,
    Dot,
    Comma,
    Eq,
    LParen,
    RParen,
    Other,
}

fn tokenize_mysql_set_sql_mode(sql: &str, mode: MysqlQuoteMode) -> Vec<SetModeTok> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let allow_sq_bs = mode.allow_single_quote_backslash();
    let allow_dq_bs = mode.allow_double_quote_backslash();

    while i < len {
        let ch = sql[i..].chars().next().unwrap_or('\0');
        if is_sql_whitespace(DbEngine::Mysql, ch) {
            i += ch.len_utf8();
        } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if bytes[i] == b'#' {
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i < len {
                if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += char_len_at(sql, i);
            }
        } else if bytes[i] == b'\'' {
            let (next_i, val, closed) = read_quoted_raw(sql, i, b'\'', allow_sq_bs);
            if !closed {
                toks.push(SetModeTok::Other);
                break;
            }
            i = next_i;
            toks.push(SetModeTok::Str(val));
        } else if bytes[i] == b'"' {
            let (next_i, val, closed) = read_quoted_raw(sql, i, b'"', allow_dq_bs);
            if !closed {
                toks.push(SetModeTok::Other);
                break;
            }
            i = next_i;
            if mode.ansi_quotes {
                toks.push(SetModeTok::Backtick(val));
            } else {
                toks.push(SetModeTok::Str(val));
            }
        } else if bytes[i] == b'`' {
            let (next_i, ident, closed) = read_quoted_raw(sql, i, b'`', false);
            if !closed {
                toks.push(SetModeTok::Other);
                break;
            }
            i = next_i;
            toks.push(SetModeTok::Backtick(ident));
        } else if mode.allow_bracket_quotes() && bytes[i] == b'[' {
            let (next_i, ident, closed) = read_bracket_raw(sql, i, true);
            if !closed {
                toks.push(SetModeTok::Other);
                break;
            }
            i = next_i;
            toks.push(SetModeTok::Backtick(ident));
        } else if i + 1 < len && bytes[i] == b'@' && bytes[i + 1] == b'@' {
            i += 2;
            toks.push(SetModeTok::DoubleAt);
        } else if bytes[i] == b'@' {
            i += 1;
            toks.push(SetModeTok::At);
        } else if i + 1 < len && bytes[i] == b':' && bytes[i + 1] == b'=' {
            i += 2;
            toks.push(SetModeTok::Eq);
        } else if bytes[i] == b':' {
            i += 1;
            toks.push(SetModeTok::Colon);
        } else if matches!(ch, '.' | ',' | '=' | '(' | ')') {
            i += 1;
            toks.push(match ch {
                '.' => SetModeTok::Dot,
                ',' => SetModeTok::Comma,
                '=' => SetModeTok::Eq,
                '(' => SetModeTok::LParen,
                ')' => SetModeTok::RParen,
                _ => SetModeTok::Other,
            });
        } else if is_ident_start_for_engine(DbEngine::Mysql, ch) {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let next_ch = sql[i..].chars().next().unwrap_or('\0');
                if !is_ident_continue_for_engine(DbEngine::Mysql, next_ch) {
                    break;
                }
                i += next_ch.len_utf8();
            }
            toks.push(SetModeTok::Word(sql[start..i].to_ascii_uppercase()));
        } else {
            i += ch.len_utf8();
            toks.push(SetModeTok::Other);
        }
    }
    toks
}

fn is_session_sql_mode_name(tok: &SetModeTok) -> bool {
    match tok {
        SetModeTok::Word(w) | SetModeTok::Backtick(w) => w.eq_ignore_ascii_case("SQL_MODE"),
        _ => false,
    }
}

fn is_session_sql_mode_sysvar(rhs: &[SetModeTok]) -> bool {
    match rhs {
        [SetModeTok::DoubleAt, t] => is_session_sql_mode_name(t),
        [
            SetModeTok::DoubleAt,
            SetModeTok::Word(scope),
            SetModeTok::Dot,
            t,
        ] if scope == "SESSION" || scope == "LOCAL" => is_session_sql_mode_name(t),
        _ => false,
    }
}

fn split_top_level_commas(toks: &[SetModeTok]) -> Vec<&[SetModeTok]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for (idx, tok) in toks.iter().enumerate() {
        match tok {
            SetModeTok::LParen => depth += 1,
            SetModeTok::RParen => depth = depth.saturating_sub(1),
            SetModeTok::Comma if depth == 0 => {
                parts.push(&toks[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&toks[start..]);
    parts
}

pub(super) const MAX_SQL_MODE_EXPR_DEPTH: usize = 32;
const MAX_SQL_MODE_EXPR_STEPS: usize = 256;
const MAX_SQL_MODE_EXPR_BYTES: usize = 8 * 1024;

fn strip_wrapping_parens(rhs: &[SetModeTok]) -> &[SetModeTok] {
    let leading = rhs.iter().take_while(|t| matches!(t, SetModeTok::LParen)).count();
    let trailing = rhs.iter().rev().take_while(|t| matches!(t, SetModeTok::RParen)).count();
    let max_pairs = leading.min(trailing);
    if max_pairs == 0 || max_pairs * 2 >= rhs.len() {
        return rhs;
    }
    let mut depth = max_pairs;
    let mut min_depth = max_pairs;
    for tok in &rhs[max_pairs..rhs.len() - max_pairs] {
        match tok {
            SetModeTok::LParen => depth += 1,
            SetModeTok::RParen => {
                if depth == 0 {
                    return rhs;
                }
                depth -= 1;
                min_depth = min_depth.min(depth);
            }
            _ => {}
        }
    }
    if depth != max_pairs {
        return rhs;
    }
    &rhs[min_depth..rhs.len() - min_depth]
}

fn eval_mysql_sql_mode_expr(rhs: &[SetModeTok], current_mode: MysqlQuoteMode) -> Option<String> {
    let mut steps = 0usize;
    eval_mysql_sql_mode_expr_depth(rhs, current_mode, 0, &mut steps)
}

fn eval_mysql_sql_mode_expr_depth(
    rhs: &[SetModeTok],
    current_mode: MysqlQuoteMode,
    depth: usize,
    steps: &mut usize,
) -> Option<String> {
    *steps += 1;
    if depth >= MAX_SQL_MODE_EXPR_DEPTH || *steps > MAX_SQL_MODE_EXPR_STEPS {
        return None;
    }
    let rhs = strip_wrapping_parens(rhs);
    if rhs.is_empty() {
        return None;
    }
    if rhs.iter().all(|t| matches!(t, SetModeTok::Str(_))) {
        let mut total_len = 0usize;
        for tok in rhs {
            if let SetModeTok::Str(s) = tok {
                total_len = total_len.checked_add(s.len())?;
                if total_len > MAX_SQL_MODE_EXPR_BYTES {
                    return None;
                }
            }
        }
        let mut out = String::with_capacity(total_len);
        for tok in rhs {
            if let SetModeTok::Str(s) = tok {
                out.push_str(s);
            }
        }
        return Some(out);
    }
    if is_session_sql_mode_sysvar(rhs) {
        return Some(current_mode.as_sql_mode_string().to_owned());
    }
    if let [SetModeTok::Word(fn_name), SetModeTok::LParen, inner @ .., SetModeTok::RParen] = rhs
        && (fn_name == "CONCAT" || fn_name == "CONCAT_WS")
    {
        let args = split_top_level_commas(inner);
        let mut vals = Vec::with_capacity(args.len());
        for arg in args {
            vals.push(eval_mysql_sql_mode_expr_depth(
                arg,
                current_mode,
                depth + 1,
                steps,
            )?);
        }
        if fn_name == "CONCAT" {
            let mut total_len = 0usize;
            for v in &vals {
                total_len = total_len.checked_add(v.len())?;
                if total_len > MAX_SQL_MODE_EXPR_BYTES {
                    return None;
                }
            }
            let mut out = String::with_capacity(total_len);
            for v in vals {
                out.push_str(&v);
            }
            return Some(out);
        }
        let (sep, rest) = vals.split_first()?;
        let mut total_len = 0usize;
        for (pos, v) in rest.iter().enumerate() {
            let sep_len = if pos > 0 { sep.len() } else { 0 };
            total_len = total_len.checked_add(sep_len)?.checked_add(v.len())?;
            if total_len > MAX_SQL_MODE_EXPR_BYTES {
                return None;
            }
        }
        let mut out = String::with_capacity(total_len);
        for (pos, v) in rest.iter().enumerate() {
            if pos > 0 {
                out.push_str(sep);
            }
            out.push_str(v);
        }
        return Some(out);
    }
    None
}

fn set_statement_assigns_sql_mode(assigns: &[SetModeTok]) -> bool {
    for assign in split_top_level_commas(assigns) {
        let mut depth = 0usize;
        let eq_pos = assign.iter().position(|tok| match tok {
            SetModeTok::LParen => {
                depth += 1;
                false
            }
            SetModeTok::RParen => {
                depth = depth.saturating_sub(1);
                false
            }
            SetModeTok::Eq if depth == 0 => true,
            _ => false,
        });
        let Some(eq_idx) = eq_pos else {
            continue;
        };
        let lhs = &assign[..eq_idx];
        let matches_sql_mode = match lhs {
            [t] => is_session_sql_mode_name(t),
            [SetModeTok::Word(scope), t] if scope == "SESSION" || scope == "LOCAL" => {
                is_session_sql_mode_name(t)
            }
            [SetModeTok::DoubleAt, t] => is_session_sql_mode_name(t),
            [
                SetModeTok::DoubleAt,
                SetModeTok::Word(scope),
                SetModeTok::Dot,
                t,
            ] if scope == "SESSION" || scope == "LOCAL" => is_session_sql_mode_name(t),
            _ => false,
        };
        if matches_sql_mode {
            return true;
        }
    }
    false
}

fn strip_mariadb_set_mode_statement_prefix(mut toks: &[SetModeTok]) -> (&[SetModeTok], bool) {
    let mut outer_sets_sql_mode = false;
    while matches!(
        toks,
        [SetModeTok::Word(a), SetModeTok::Word(b), ..] if a == "SET" && b == "STATEMENT"
    ) {
        let mut depth = 0usize;
        let Some(for_idx) = toks[2..].iter().position(|tok| match tok {
            SetModeTok::LParen => {
                depth += 1;
                false
            }
            SetModeTok::RParen => {
                depth = depth.saturating_sub(1);
                false
            }
            SetModeTok::Word(w) if depth == 0 && w == "FOR" => true,
            _ => false,
        }) else {
            return (toks, outer_sets_sql_mode);
        };
        if set_statement_assigns_sql_mode(&toks[2..2 + for_idx]) {
            outer_sets_sql_mode = true;
        }
        toks = &toks[2 + for_idx + 1..];
    }
    (toks, outer_sets_sql_mode)
}

fn strip_leading_block_label_set_mode(toks: &[SetModeTok]) -> &[SetModeTok] {
    if let [
        SetModeTok::Word(_) | SetModeTok::Backtick(_),
        SetModeTok::Colon,
        rest @ ..,
    ] = toks
    {
        rest
    } else {
        toks
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MysqlSqlModeTransition {
    Unchanged,
    Known(MysqlQuoteMode),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConditionalCommentModePolicy {
    FailClosed,
    IgnoreConditional,
}

fn parse_inline_mysql_set_sql_mode_unwrapped(
    unwrapped: &str,
    current_mode: MysqlQuoteMode,
) -> MysqlSqlModeTransition {
    let raw_toks = tokenize_mysql_set_sql_mode(unwrapped, current_mode);
    let (toks, outer_sets_sql_mode) = strip_mariadb_set_mode_statement_prefix(&raw_toks);
    if outer_sets_sql_mode {
        // MariaDB SET STATEMENT sql_mode=... FOR <stmt> saves sql_mode before the inner
        // statement runs and restores current_mode when it exits (R18-5).
        return MysqlSqlModeTransition::Unchanged;
    }
    if matches!(
        toks.first(),
        Some(SetModeTok::Word(w)) if w == "EXECUTE" || w == "CALL"
    ) {
        return MysqlSqlModeTransition::Unknown;
    }
    let compound_toks = strip_leading_block_label_set_mode(toks);
    if matches!(
        compound_toks.first(),
        Some(SetModeTok::Word(w))
            if matches!(w.as_str(), "BEGIN" | "IF" | "CASE" | "LOOP" | "WHILE" | "REPEAT" | "FOR")
    ) && compound_toks.iter().any(|t| {
        matches!(t, SetModeTok::Word(w) if w == "EXECUTE" || w == "CALL")
            || is_session_sql_mode_name(t)
    }) {
        return MysqlSqlModeTransition::Unknown;
    }
    if !matches!(toks.first(), Some(SetModeTok::Word(w)) if w == "SET")
        || matches!(
            toks,
            [SetModeTok::Word(a), SetModeTok::Word(b), ..] if a == "SET" && b == "STATEMENT"
        )
    {
        return MysqlSqlModeTransition::Unchanged;
    }
    let mut transition = MysqlSqlModeTransition::Unchanged;
    // MySQL comma-separated SET inherits the most recent GLOBAL/PERSIST/SESSION/LOCAL modifier
    // for subsequent unqualified system variables while `@@scope.` and `@user` do not change it.
    let mut inherited_is_session = true;
    for assign in split_top_level_commas(&toks[1..]) {
        let mut depth = 0usize;
        let eq_pos = assign.iter().position(|tok| match tok {
            SetModeTok::LParen => {
                depth += 1;
                false
            }
            SetModeTok::RParen => {
                depth = depth.saturating_sub(1);
                false
            }
            SetModeTok::Eq if depth == 0 => true,
            _ => false,
        });
        let Some(eq_idx) = eq_pos else {
            continue;
        };
        let lhs = &assign[..eq_idx];
        let rhs = &assign[eq_idx + 1..];
        let is_session = match lhs {
            [SetModeTok::Word(scope), ..]
                if matches!(scope.as_str(), "GLOBAL" | "PERSIST" | "PERSIST_ONLY") =>
            {
                inherited_is_session = false;
                false
            }
            [SetModeTok::Word(scope), rest @ ..] if scope == "SESSION" || scope == "LOCAL" => {
                inherited_is_session = true;
                matches!(rest, [t] if is_session_sql_mode_name(t))
            }
            [t] => inherited_is_session && is_session_sql_mode_name(t),
            [SetModeTok::DoubleAt, t] => is_session_sql_mode_name(t),
            [
                SetModeTok::DoubleAt,
                SetModeTok::Word(scope),
                SetModeTok::Dot,
                t,
            ] if scope == "SESSION" || scope == "LOCAL" => is_session_sql_mode_name(t),
            _ => false,
        };
        if !is_session {
            continue;
        }
        transition = match eval_mysql_sql_mode_expr(rhs, current_mode) {
            Some(mode_str) => MysqlSqlModeTransition::Known(
                MysqlQuoteMode::from_sql_mode(&mode_str)
                    .with_server_version(current_mode.server_version),
            ),
            None => MysqlSqlModeTransition::Unknown,
        };
    }
    transition
}

pub(crate) fn parse_inline_mysql_set_sql_mode(
    stmt_sql: &str,
    current_mode: MysqlQuoteMode,
    conditional_policy: ConditionalCommentModePolicy,
) -> MysqlSqlModeTransition {
    if !mysql_stmt_may_touch_sql_mode_text(stmt_sql) {
        return MysqlSqlModeTransition::Unchanged;
    }
    if let Some(sv) = current_mode.server_version {
        let mut combined: Option<MysqlSqlModeTransition> = None;
        for policy in mysql_policies_for_known_server(stmt_sql, sv) {
            let (unwrapped, ended_in_quote, _) =
                unwrap_mysql_executable_comments_with_policy(stmt_sql, current_mode, policy);
            let res = if ended_in_quote {
                MysqlSqlModeTransition::Unchanged
            } else {
                parse_inline_mysql_set_sql_mode_unwrapped(&unwrapped, current_mode)
            };
            match combined {
                None => combined = Some(res),
                Some(prev) if prev == res => {}
                Some(_) => return MysqlSqlModeTransition::Unknown,
            }
        }
        return combined.unwrap_or(MysqlSqlModeTransition::Unchanged);
    }
    let (uncond_sql, uncond_in_quote, saw_conditional) = unwrap_mysql_executable_comments_with_policy(
        stmt_sql,
        current_mode,
        MysqlCommentPolicy::UnconditionalOnly,
    );
    if saw_conditional && matches!(conditional_policy, ConditionalCommentModePolicy::FailClosed) {
        return MysqlSqlModeTransition::Unknown;
    }
    if uncond_in_quote {
        MysqlSqlModeTransition::Unchanged
    } else {
        parse_inline_mysql_set_sql_mode_unwrapped(&uncond_sql, current_mode)
    }
}

fn mysql_statement_parses_in_mode(stmt_sql: &str, mode: MysqlQuoteMode) -> bool {
    let (unwrapped, ended_in_quote) = unwrap_mysql_executable_comments_with_mode(stmt_sql, mode);
    if ended_in_quote {
        return false;
    }
    let normalized = mysql_normalize_for_parser(&unwrapped, mode);
    Parser::parse_sql(&MySqlDialect {}, &normalized).is_ok()
}

pub(super) fn mysql_unparsed_count(
    stmts: &[SqlStatement],
    initial_mode: MysqlQuoteMode,
    track_inline_sql_mode: bool,
) -> usize {
    let mut active = Some(initial_mode);
    let mut unparsed = 0usize;
    for stmt in stmts {
        match active {
            Some(mode) => {
                if !mysql_statement_parses_in_mode(&stmt.sql, mode) {
                    unparsed += 1;
                }
                if track_inline_sql_mode {
                    match parse_inline_mysql_set_sql_mode(
                        &stmt.sql,
                        mode,
                        ConditionalCommentModePolicy::IgnoreConditional,
                    ) {
                        MysqlSqlModeTransition::Known(next) => active = Some(next),
                        MysqlSqlModeTransition::Unknown => active = None,
                        MysqlSqlModeTransition::Unchanged => {}
                    }
                }
            }
            None => {
                let mut candidates = vec![
                    MysqlQuoteMode::DEFAULT.with_server_version(initial_mode.server_version),
                    MysqlQuoteMode::ANSI_QUOTES.with_server_version(initial_mode.server_version),
                    MysqlQuoteMode::NO_BACKSLASH_ESCAPES
                        .with_server_version(initial_mode.server_version),
                    MysqlQuoteMode::ANSI_AND_NO_BACKSLASH
                        .with_server_version(initial_mode.server_version),
                ];
                if stmt.sql.contains('[') {
                    candidates.push(
                        MysqlQuoteMode::MSSQL.with_server_version(initial_mode.server_version),
                    );
                    candidates.push(
                        MysqlQuoteMode::MSSQL_AND_NO_BACKSLASH
                            .with_server_version(initial_mode.server_version),
                    );
                }
                let any_ok = candidates
                    .into_iter()
                    .any(|m| mysql_statement_parses_in_mode(&stmt.sql, m));
                if !any_ok {
                    unparsed += 1;
                }
            }
        }
    }
    unparsed
}

