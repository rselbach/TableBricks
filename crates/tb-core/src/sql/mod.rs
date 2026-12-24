mod credentials;
mod format;
mod mysql_mode;
mod pg_mode;
mod split;

pub use credentials::{
    batch_sets_credentials_with_mysql_mode, batch_sets_credentials_with_session_mode,
    sql_sets_credentials, sql_sets_credentials_with_mysql_mode,
    sql_sets_credentials_with_session_mode,
};
pub use format::format_sql;
pub use mysql_mode::{MysqlFlavor, MysqlQuoteMode, MysqlServerVersion};
pub(crate) use mysql_mode::{
    ConditionalCommentModePolicy, MysqlCommentPolicy, MysqlSqlModeTransition,
    is_closed_mysql_string_literal, mysql_normalize_for_parser, mysql_policies_for_known_server,
    mysql_stmt_may_touch_sql_mode_text, parse_inline_mysql_set_sql_mode,
    plausible_mysql_comment_policies, strip_all_mariadb_set_statement_prefixes,
    unwrap_mysql_executable_comments_with_policy,
};
pub use pg_mode::{
    PostgresSavepointMode, PostgresServerEncoding, PostgresSessionMode, PostgresTxState,
};
pub(crate) use pg_mode::{
    MAX_TRACKED_PG_SAVEPOINTS, PG_DEFAULT_MAX_IDENT_BYTES, PgScsChange, PgScsTracker,
    parse_inline_pg_scs_change, parse_pg_bool_guc, pg_normalize_legacy_escape_strings,
};
pub use split::{
    cursor_line_col, mysql_slice_has_multiple_statements, postgres_slice_has_multiple_statements,
    split_statements, split_statements_for_engine, split_statements_for_engine_with_mysql_mode,
    split_statements_for_engine_with_session_mode, statement_at_cursor,
    statement_at_cursor_for_engine, statement_at_cursor_for_engine_with_mysql_mode,
    statement_at_cursor_for_engine_with_session_mode, validate_mysql_single_statement_batch,
};
pub(crate) use split::{
    extract_mariadb_compound_inner_statements, split_unwrapped_top_level_statements,
    unwrapped_sql_has_multiple_statements,
};

use std::collections::VecDeque;
use crate::connection::DbEngine;
use mysql_mode::mysql_executable_comment_prefix_len;

/// A single non-empty SQL statement slice with byte offsets into its source editor buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlStatement {
    pub sql: String,
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanState {
    Normal,
    SingleQuote,
    PlainSingleQuote,
    EscapeSingleQuote,
    DoubleQuote,
    BacktickQuote,
    BracketQuote,
    LineComment,
    BlockComment(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeContinuation {
    None,
    AfterClose,
    AfterNewline,
    PlainAfterClose,
    PlainAfterNewline,
}

pub(crate) fn is_sql_whitespace(engine: DbEngine, ch: char) -> bool {
    match engine {
        DbEngine::Postgres | DbEngine::Mysql => {
            matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
        }
        DbEngine::Sqlite => ch.is_ascii_whitespace(),
    }
}

/// Trims leading and trailing SQL whitespace recognized by `engine`, preserving non-SQL
/// Unicode whitespace (such as U+00A0) so scanners and database executors see identical text.
pub fn trim_sql_whitespace_for_engine(engine: DbEngine, s: &str) -> &str {
    s.trim_matches(|c: char| is_sql_whitespace(engine, c))
}

fn is_non_ascii_ident_char(ch: char) -> bool {
    !ch.is_ascii() && !ch.is_whitespace() && ch != '\u{feff}'
}

pub(crate) fn is_ident_continue_for_engine(engine: DbEngine, ch: char) -> bool {
    match engine {
        // PG scan.l treats every non-ASCII byte (\200-\377) as an identifier character.
        DbEngine::Postgres => ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' || !ch.is_ascii(),
        DbEngine::Mysql | DbEngine::Sqlite => {
            ch.is_alphanumeric() || ch == '_' || ch == '$' || is_non_ascii_ident_char(ch)
        }
    }
}

pub(crate) fn is_ident_start_for_engine(engine: DbEngine, ch: char) -> bool {
    match engine {
        DbEngine::Postgres => ch.is_ascii_alphabetic() || ch == '_' || !ch.is_ascii(),
        DbEngine::Mysql => {
            ch.is_alphabetic() || ch == '_' || ch == '$' || is_non_ascii_ident_char(ch)
        }
        DbEngine::Sqlite => ch.is_alphabetic() || ch == '_' || is_non_ascii_ident_char(ch),
    }
}

pub(crate) fn is_dash_comment_start(engine: DbEngine, sql: &str, i: usize) -> bool {
    let bytes = sql.as_bytes();
    if i + 1 >= bytes.len() || bytes[i] != b'-' || bytes[i + 1] != b'-' {
        return false;
    }
    if engine != DbEngine::Mysql {
        return true;
    }
    bytes
        .get(i + 2)
        .is_none_or(|&b| b.is_ascii_control() || b == b' ')
}

fn preceded_by_ident(engine: DbEngine, input: &str, idx: usize) -> bool {
    input[..idx]
        .chars()
        .next_back()
        .is_some_and(|ch| is_ident_continue_for_engine(engine, ch))
}

pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Live session dialect configuration used by statement splitting, safety inspection, and history filtering.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SqlSessionMode {
    pub mysql: Option<MysqlQuoteMode>,
    pub postgres: Option<PostgresSessionMode>,
}

impl SqlSessionMode {
    /// Creates a [`SqlSessionMode`] carrying an optional live MySQL [`MysqlQuoteMode`].
    pub const fn mysql(mysql: Option<MysqlQuoteMode>) -> Self {
        Self {
            mysql,
            postgres: None,
        }
    }

    /// Creates a [`SqlSessionMode`] carrying PostgreSQL's `standard_conforming_strings` setting.
    pub const fn postgres(standard_conforming_strings: bool) -> Self {
        Self {
            mysql: None,
            postgres: Some(PostgresSessionMode::new(standard_conforming_strings)),
        }
    }

    /// Creates a [`SqlSessionMode`] carrying an optional live [`PostgresSessionMode`].
    pub const fn postgres_mode(postgres: Option<PostgresSessionMode>) -> Self {
        Self {
            mysql: None,
            postgres,
        }
    }

    /// Returns PostgreSQL's `standard_conforming_strings` mode (defaulting to `true` when unset).
    pub const fn pg_standard_conforming_strings(&self) -> bool {
        match &self.postgres {
            Some(mode) => mode.standard_conforming_strings,
            None => true,
        }
    }

    /// Returns PostgreSQL's tracked [`PostgresSessionMode`] (defaulting to `scs = true` outside tx when unset).
    pub fn pg_session_mode(&self) -> PostgresSessionMode {
        match &self.postgres {
            Some(mode) => mode.clone(),
            None => PostgresSessionMode::new(true),
        }
    }
}

fn is_dollar_tag_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || !b.is_ascii()
}

fn is_dollar_tag_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

fn parse_dollar_tag(slice: &str) -> Option<&str> {
    let rest = slice.strip_prefix('$')?;
    let end = rest.find('$')?;
    let inner = &rest[..end];
    if inner.is_empty()
        || (inner.bytes().next().is_some_and(is_dollar_tag_start)
            && inner.bytes().all(is_dollar_tag_continue))
    {
        return Some(&slice[..end + 2]);
    }
    None
}

fn push_trimmed_statement(
    input: &str,
    raw_start: usize,
    raw_end: usize,
    engine: DbEngine,
    out: &mut Vec<SqlStatement>,
) {
    let (start_byte, end_byte, trimmed) = trim_span(input, raw_start, raw_end, engine);
    if has_executable_sql_for_engine(trimmed, engine) {
        out.push(SqlStatement {
            sql: trimmed.to_owned(),
            start_byte,
            end_byte,
        });
    }
}

fn trim_span(input: &str, mut start: usize, mut end: usize, engine: DbEngine) -> (usize, usize, &str) {
    while start < end {
        let ch = input[start..end].chars().next().unwrap_or('\0');
        if !is_sql_whitespace(engine, ch) {
            break;
        }
        start += ch.len_utf8();
    }
    while end > start {
        let ch = input[start..end].chars().next_back().unwrap_or('\0');
        if !is_sql_whitespace(engine, ch) {
            break;
        }
        end -= ch.len_utf8();
    }
    (start, end, &input[start..end])
}

/// Returns `true` if `sql` contains at least one non-whitespace token outside comments.
pub fn has_executable_sql(sql: &str) -> bool {
    has_executable_sql_for_engine(sql, DbEngine::Postgres)
}

/// Returns `true` if `sql` contains at least one non-whitespace token outside dialect comments.
pub fn has_executable_sql_for_engine(sql: &str, engine: DbEngine) -> bool {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let allow_hash = engine == DbEngine::Mysql;
    let allow_nested_block_comments = engine == DbEngine::Postgres;
    let line_comment_ends_on_cr = engine == DbEngine::Postgres;
    let mut mysql_exec_depth = 0usize;
    let mut i = 0usize;
    while i < len {
        let ch = sql[i..].chars().next().unwrap_or('\0');
        if is_sql_whitespace(engine, ch) {
            i += ch.len_utf8();
        } else if is_dash_comment_start(engine, sql, i) {
            i += 2;
            while i < len && bytes[i] != b'\n' && (!line_comment_ends_on_cr || bytes[i] != b'\r') {
                i += char_len_at(sql, i);
            }
        } else if allow_hash && bytes[i] == b'#' {
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
        } else if mysql_exec_depth > 0 && i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
            mysql_exec_depth -= 1;
            i += 2;
        } else if engine == DbEngine::Mysql
            && let Some(prefix_len) = mysql_executable_comment_prefix_len(&sql[i..])
        {
            i += prefix_len;
            mysql_exec_depth += 1;
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if allow_nested_block_comments && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += char_len_at(sql, i);
                }
            }
        } else {
            return true;
        }
    }
    false
}

pub(crate) fn char_len_at(s: &str, idx: usize) -> usize {
    s[idx..].chars().next().map_or(1, char::len_utf8)
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn read_bracket_raw(input: &str, mut i: usize, allow_double_close_escape: bool) -> (usize, String, bool) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut closed = false;
    i += 1;
    while i < len {
        if bytes[i] == b']' {
            if allow_double_close_escape && i + 1 < len && bytes[i + 1] == b']' {
                out.push(']');
                i += 2;
            } else {
                i += 1;
                closed = true;
                break;
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    (i, out, closed)
}

fn read_quoted_raw(input: &str, mut i: usize, quote: u8, allow_backslash: bool) -> (usize, String, bool) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut closed = false;
    i += 1;
    while i < len {
        if allow_backslash && bytes[i] == b'\\' {
            i += 1;
            if i < len {
                let ch = input[i..].chars().next().unwrap_or('\0');
                match ch {
                    '0' => out.push('\0'),
                    'b' => out.push('\x08'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'Z' => out.push('\x1a'),
                    '%' => out.push_str("\\%"),
                    '_' => out.push_str("\\_"),
                    _ => out.push(ch),
                }
                i += ch.len_utf8();
            }
        } else if bytes[i] == quote {
            if i + 1 < len && bytes[i + 1] == quote {
                out.push(quote as char);
                i += 2;
            } else {
                i += 1;
                closed = true;
                break;
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    (i, out, closed)
}

pub(crate) fn skip_quoted_bytes(input: &str, i: usize, quote: u8, allow_backslash: bool) -> usize {
    read_quoted_raw(input, i, quote, allow_backslash).0
}

pub(crate) fn skip_bracket_bytes(input: &str, i: usize, allow_double_close_escape: bool) -> usize {
    read_bracket_raw(input, i, allow_double_close_escape).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_handles_mysql_and_sqlite_dialects() {
        let mysql_sql = "SELECT 'a\\';b', `col;1` FROM `tbl`; # hash ; comment\nSELECT 2;";
        let stmts = split_statements_for_engine(mysql_sql, DbEngine::Mysql);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0].sql, "SELECT 'a\\';b', `col;1` FROM `tbl`");
        assert!(stmts[1].sql.ends_with("SELECT 2"));

        let pg_sql = "SELECT 'a\\' ; SELECT 2;";
        let pg_stmts = split_statements_for_engine(pg_sql, DbEngine::Postgres);
        assert_eq!(pg_stmts.len(), 2);

        let sqlite_sql = "PRAGMA table_info(`my``tbl`); SELECT 1;";
        let sl_stmts = split_statements_for_engine(sqlite_sql, DbEngine::Sqlite);
        assert_eq!(sl_stmts.len(), 2);

        let formatted = format_sql("pragma table_info(`students`); replace into `students` values (1);");
        assert!(formatted.contains("PRAGMA"));
        assert!(formatted.contains("`students`"));
        assert!(formatted.contains("REPLACE"));
    }

    #[test]
    fn is_closed_mysql_string_literal_respects_quote_mode() {
        let sq_trailing_bs = "'/tmp/greendale\\'";
        assert!(!is_closed_mysql_string_literal(sq_trailing_bs, 0, MysqlQuoteMode::DEFAULT));
        assert!(is_closed_mysql_string_literal(
            sq_trailing_bs,
            0,
            MysqlQuoteMode::NO_BACKSLASH_ESCAPES
        ));

        let sq_escaped_then_close = "'/tmp/greendale\\''";
        assert!(is_closed_mysql_string_literal(sq_escaped_then_close, 0, MysqlQuoteMode::DEFAULT));
        assert!(!is_closed_mysql_string_literal(
            sq_escaped_then_close,
            0,
            MysqlQuoteMode::NO_BACKSLASH_ESCAPES
        ));

        let dq_plain = "\"/tmp/greendale\"";
        assert!(is_closed_mysql_string_literal(dq_plain, 0, MysqlQuoteMode::DEFAULT));
        assert!(!is_closed_mysql_string_literal(dq_plain, 0, MysqlQuoteMode::ANSI_QUOTES));

        let dq_trailing_bs = "\"/tmp/greendale\\\"";
        assert!(!is_closed_mysql_string_literal(dq_trailing_bs, 0, MysqlQuoteMode::DEFAULT));
        assert!(is_closed_mysql_string_literal(
            dq_trailing_bs,
            0,
            MysqlQuoteMode::NO_BACKSLASH_ESCAPES
        ));
        assert!(!is_closed_mysql_string_literal(
            dq_trailing_bs,
            0,
            MysqlQuoteMode::ANSI_AND_NO_BACKSLASH
        ));
    }
}
