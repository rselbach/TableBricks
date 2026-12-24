use super::*;

use super::mysql_mode::*;
use super::pg_mode::*;

fn is_sqlite_trigger_header(words: &[String]) -> bool {
    let rest = match words {
        [a, b, c, rest @ ..] if a == "EXPLAIN" && b == "QUERY" && c == "PLAN" => rest,
        [a, rest @ ..] if a == "EXPLAIN" => rest,
        _ => words,
    };
    rest.first().is_some_and(|w| w == "CREATE")
        && (rest.get(1).is_some_and(|w| w == "TRIGGER")
            || (rest.get(1).is_some_and(|w| w == "TEMP" || w == "TEMPORARY")
                && rest.get(2).is_some_and(|w| w == "TRIGGER")))
}

fn is_pg_routine_header(words: &[String]) -> bool {
    match words {
        [a, b, ..] if a == "CREATE" && (b == "FUNCTION" || b == "PROCEDURE") => true,
        [a, b, c, d, ..]
            if a == "CREATE" && b == "OR" && c == "REPLACE" && (d == "FUNCTION" || d == "PROCEDURE") =>
        {
            true
        }
        _ => false,
    }
}

fn is_pg_rule_header(words: &[String]) -> bool {
    match words {
        [a, b, ..] if a == "CREATE" && b == "RULE" => true,
        [a, b, c, d, ..] if a == "CREATE" && b == "OR" && c == "REPLACE" && d == "RULE" => true,
        _ => false,
    }
}

/// Splits PostgreSQL SQL text on top-level `;` while respecting quotes, `--` comments,
/// nested `/* ... */` comments, and `$tag$...$tag$` dollar-quoted blocks.
pub fn split_statements(input: &str) -> Vec<SqlStatement> {
    split_statements_for_engine(input, DbEngine::Postgres)
}

/// Splits SQL text on top-level `;` using dialect-specific quoting and comment rules.
pub fn split_statements_for_engine(input: &str, engine: DbEngine) -> Vec<SqlStatement> {
    split_statements_for_engine_with_mysql_mode(input, engine, None)
}

fn extend_shifted_statements(
    out: &mut Vec<SqlStatement>,
    mut stmts: Vec<SqlStatement>,
    base_offset: usize,
) {
    if base_offset > 0 {
        for s in &mut stmts {
            s.start_byte += base_offset;
            s.end_byte += base_offset;
        }
    }
    out.extend(stmts);
}

/// Splits SQL text on top-level `;` using `engine` and an optional live MySQL [`MysqlQuoteMode`].
pub fn split_statements_for_engine_with_mysql_mode(
    input: &str,
    engine: DbEngine,
    mysql_mode: Option<MysqlQuoteMode>,
) -> Vec<SqlStatement> {
    split_statements_for_engine_with_session_mode(
        input,
        engine,
        SqlSessionMode::mysql(mysql_mode),
    )
}

/// Splits SQL text on top-level `;` using `engine` and live [`SqlSessionMode`] flags.
pub fn split_statements_for_engine_with_session_mode(
    input: &str,
    engine: DbEngine,
    session_mode: SqlSessionMode,
) -> Vec<SqlStatement> {
    split_statements_for_engine_with_session_opts(input, engine, session_mode, true)
}

const MAX_PG_FALLBACK_SCORE_DEPTH: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PgFallbackScore {
    unparsed: usize,
    unclosed: bool,
    unclosed_tail_len: usize,
}

fn single_pg_scan_score(
    slice_len: usize,
    scan: &SplitScanResult,
    start_mode: &PostgresSessionMode,
    track_inline_sql_mode: bool,
) -> PgFallbackScore {
    let (delimited_stmts, undelimited_tail_stmt) =
        if scan.tail_undelimited && !scan.statements.is_empty() {
            let complete_len = scan.statements.len() - 1;
            (&scan.statements[..complete_len], Some(&scan.statements[complete_len]))
        } else {
            (scan.statements.as_slice(), None)
        };
    let (unclosed, unclosed_tail_len, closing_suffix) = match scan.pg_unfinished_tail {
        Some(ref tail) => (
            true,
            slice_len.saturating_sub(tail.start_byte),
            Some(tail.closing_suffix.as_str()),
        ),
        None => (scan.unclosed, 0, None),
    };

    let mut tracker = PgScsTracker::from_mode(start_mode);
    let mut unparsed = 0usize;
    for stmt in delimited_stmts {
        let parses = match tracker.active {
            Some(scs) => pg_statement_parses_in_scs(&stmt.sql, scs),
            None => {
                pg_statement_parses_in_scs(&stmt.sql, true)
                    || pg_statement_parses_in_scs(&stmt.sql, false)
            }
        };
        if !parses {
            unparsed += 1;
        }
        if track_inline_sql_mode {
            tracker.apply(&stmt.sql);
        }
    }

    if let Some(tail_stmt) = undelimited_tail_stmt {
        let closed_buf = closing_suffix.map(|suffix| format!("{}{}", tail_stmt.sql, suffix));
        let tail_sql = closed_buf.as_deref().unwrap_or(tail_stmt.sql.as_str());
        let parses = match tracker.active {
            Some(scs) => pg_closed_tail_parses_in_scs(tail_sql, scs),
            None => {
                pg_closed_tail_parses_in_scs(tail_sql, true)
                    || pg_closed_tail_parses_in_scs(tail_sql, false)
            }
        };
        if !parses {
            unparsed += 1;
        }
    }

    PgFallbackScore {
        unparsed,
        unclosed,
        unclosed_tail_len,
    }
}

fn score_pg_candidate_to_end(
    slice: &str,
    scan: &SplitScanResult,
    start_mode: &PostgresSessionMode,
    track_inline_sql_mode: bool,
    depth: usize,
) -> PgFallbackScore {
    let mut score = single_pg_scan_score(slice.len(), scan, start_mode, track_inline_sql_mode);
    let Some(mut pos) = scan.dyn_offset else {
        return score;
    };
    if pos >= slice.len() {
        return score;
    }
    let Some(mut carried) = scan.next_pg_mode.clone() else {
        return score;
    };

    while pos < slice.len() {
        let sub = &slice[pos..];
        let mut mode_on = carried.clone();
        mode_on.standard_conforming_strings = true;
        let mut chosen = split_statements_with_opts(
            sub,
            DbEngine::Postgres,
            MysqlQuoteMode::DEFAULT,
            &mode_on,
            track_inline_sql_mode,
            false,
        );
        let chosen_mode = mode_on;
        let mut chosen_score =
            single_pg_scan_score(sub.len(), &chosen, &chosen_mode, track_inline_sql_mode);

        if chosen.unclosed || chosen.saw_escaped_quote {
            let mut mode_off = carried.clone();
            mode_off.standard_conforming_strings = false;
            let off = split_statements_with_opts(
                sub,
                DbEngine::Postgres,
                MysqlQuoteMode::DEFAULT,
                &mode_off,
                track_inline_sql_mode,
                false,
            );
            let chosen_end = chosen.dyn_offset.unwrap_or(sub.len());
            let off_end = off.dyn_offset.unwrap_or(sub.len());
            if chosen_end == off_end && chosen.next_pg_mode == off.next_pg_mode {
                let off_score =
                    single_pg_scan_score(sub.len(), &off, &mode_off, track_inline_sql_mode);
                if off.statements != chosen.statements && off_score < chosen_score {
                    chosen = off;
                    chosen_score = off_score;
                }
            } else if depth < MAX_PG_FALLBACK_SCORE_DEPTH {
                let on_total = score_pg_candidate_to_end(
                    sub,
                    &chosen,
                    &chosen_mode,
                    track_inline_sql_mode,
                    depth + 1,
                );
                let off_total = score_pg_candidate_to_end(
                    sub,
                    &off,
                    &mode_off,
                    track_inline_sql_mode,
                    depth + 1,
                );
                let best_tail = on_total.min(off_total);
                return PgFallbackScore {
                    unparsed: score.unparsed + best_tail.unparsed,
                    unclosed: score.unclosed || best_tail.unclosed,
                    unclosed_tail_len: if best_tail.unclosed {
                        best_tail.unclosed_tail_len
                    } else {
                        score.unclosed_tail_len
                    },
                };
            } else {
                let off_score =
                    single_pg_scan_score(sub.len(), &off, &mode_off, track_inline_sql_mode);
                if off.statements != chosen.statements && off_score < chosen_score {
                    chosen = off;
                    chosen_score = off_score;
                }
            }
        }

        score.unparsed += chosen_score.unparsed;
        score.unclosed |= chosen_score.unclosed;
        if chosen_score.unclosed {
            score.unclosed_tail_len = chosen_score.unclosed_tail_len;
        }
        if let Some(rel) = chosen.dyn_offset
            && rel > 0
            && pos + rel < slice.len()
        {
            pos += rel;
            if let Some(next_mode) = chosen.next_pg_mode {
                carried = next_mode;
            }
            continue;
        }
        break;
    }

    score
}

fn split_statements_for_engine_with_session_opts(
    input: &str,
    engine: DbEngine,
    session_mode: SqlSessionMode,
    track_inline_sql_mode: bool,
) -> Vec<SqlStatement> {
    let default_pg_mode = PostgresSessionMode::new(true);
    if engine == DbEngine::Sqlite {
        return split_statements_with_opts(
            input,
            engine,
            MysqlQuoteMode::DEFAULT,
            &default_pg_mode,
            track_inline_sql_mode,
            true,
        )
        .statements;
    }

    if engine == DbEngine::Postgres {
        let initial_pg = session_mode.pg_session_mode();
        let mut out = Vec::new();
        let mut cur_offset = 0usize;
        let mut cur_pg_mode = Some(initial_pg.clone());
        let mut carried_pg_mode = initial_pg;

        while cur_offset < input.len() {
            let slice = &input[cur_offset..];
            if let Some(ref pg_mode) = cur_pg_mode {
                let scan = split_statements_with_opts(
                    slice,
                    DbEngine::Postgres,
                    MysqlQuoteMode::DEFAULT,
                    pg_mode,
                    track_inline_sql_mode,
                    true,
                );
                extend_shifted_statements(&mut out, scan.statements, cur_offset);
                if let Some(rel) = scan.dyn_offset
                    && rel > 0
                    && cur_offset + rel < input.len()
                {
                    cur_offset += rel;
                    cur_pg_mode = None;
                    if let Some(next_mode) = scan.next_pg_mode {
                        carried_pg_mode = next_mode;
                    }
                    continue;
                }
                break;
            }

            let mut mode_on = carried_pg_mode.clone();
            mode_on.standard_conforming_strings = true;
            let mut best = split_statements_with_opts(
                slice,
                DbEngine::Postgres,
                MysqlQuoteMode::DEFAULT,
                &mode_on,
                track_inline_sql_mode,
                false,
            );
            if best.unclosed || best.saw_escaped_quote {
                let mut mode_off = carried_pg_mode.clone();
                mode_off.standard_conforming_strings = false;
                let off = split_statements_with_opts(
                    slice,
                    DbEngine::Postgres,
                    MysqlQuoteMode::DEFAULT,
                    &mode_off,
                    track_inline_sql_mode,
                    false,
                );
                let best_end = best.dyn_offset.unwrap_or(slice.len());
                let off_end = off.dyn_offset.unwrap_or(slice.len());
                let prefer_off = if best_end == off_end && best.next_pg_mode == off.next_pg_mode {
                    off.statements != best.statements
                        && single_pg_scan_score(slice.len(), &off, &mode_off, track_inline_sql_mode)
                            < single_pg_scan_score(slice.len(), &best, &mode_on, track_inline_sql_mode)
                } else {
                    score_pg_candidate_to_end(slice, &off, &mode_off, track_inline_sql_mode, 0)
                        < score_pg_candidate_to_end(slice, &best, &mode_on, track_inline_sql_mode, 0)
                };
                if prefer_off {
                    best = off;
                }
            }

            extend_shifted_statements(&mut out, best.statements, cur_offset);
            if let Some(rel) = best.dyn_offset
                && rel > 0
                && cur_offset + rel < input.len()
            {
                cur_offset += rel;
                if let Some(next_mode) = best.next_pg_mode {
                    carried_pg_mode = next_mode;
                }
                continue;
            }
            break;
        }

        return out;
    }

    let mysql_mode = session_mode.mysql;
    let server_version = mysql_mode.and_then(|m| m.server_version);
    let default_mode = MysqlQuoteMode::DEFAULT.with_server_version(server_version);
    let mut out = Vec::new();
    let mut cur_offset = 0usize;
    let mut cur_mode = mysql_mode;

    while cur_offset < input.len() {
        let slice = &input[cur_offset..];
        if let Some(mode) = cur_mode {
            let scan = split_statements_with_opts(
                slice,
                DbEngine::Mysql,
                mode,
                &default_pg_mode,
                track_inline_sql_mode,
                true,
            );
            extend_shifted_statements(&mut out, scan.statements, cur_offset);
            if let Some(rel) = scan.dyn_offset
                && rel > 0
                && cur_offset + rel < input.len()
            {
                cur_offset += rel;
                cur_mode = None;
                continue;
            }
            break;
        }

        let mut best = split_statements_with_opts(
            slice,
            DbEngine::Mysql,
            default_mode,
            &default_pg_mode,
            track_inline_sql_mode,
            true,
        );
        let has_brackets = slice.contains('[');
        if best.unclosed || best.saw_escaped_quote || has_brackets {
            let mut best_mode = default_mode;
            let mut best_unparsed: Option<usize> = None;
            let mut candidate_modes = vec![
                MysqlQuoteMode::ANSI_QUOTES,
                MysqlQuoteMode::NO_BACKSLASH_ESCAPES,
                MysqlQuoteMode::ANSI_AND_NO_BACKSLASH,
            ];
            if has_brackets {
                candidate_modes.push(MysqlQuoteMode::MSSQL);
                candidate_modes.push(MysqlQuoteMode::MSSQL_AND_NO_BACKSLASH);
            }
            for base_mode in candidate_modes {
                let mode = base_mode.with_server_version(server_version);
                let cand = split_statements_with_opts(
                    slice,
                    DbEngine::Mysql,
                    mode,
                    &default_pg_mode,
                    track_inline_sql_mode,
                    true,
                );
                if cand.unclosed {
                    continue;
                }
                if best.unclosed {
                    best = cand;
                    best_mode = mode;
                    best_unparsed = None;
                    continue;
                }
                if cand.statements != best.statements || !best_mode.quote_flags_eq(MysqlQuoteMode::DEFAULT) {
                    let base_unparsed = *best_unparsed.get_or_insert_with(|| {
                        mysql_unparsed_count(&best.statements, best_mode, track_inline_sql_mode)
                    });
                    let cand_unparsed =
                        mysql_unparsed_count(&cand.statements, mode, track_inline_sql_mode);
                    if cand_unparsed < base_unparsed {
                        best = cand;
                        best_mode = mode;
                        best_unparsed = Some(cand_unparsed);
                    }
                }
            }
        }

        extend_shifted_statements(&mut out, best.statements, cur_offset);
        if let Some(rel) = best.dyn_offset
            && rel > 0
            && cur_offset + rel < input.len()
        {
            cur_offset += rel;
            continue;
        }
        break;
    }

    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MysqlCompoundKind {
    Begin,
    If,
    Case,
    Loop,
    While,
    Repeat,
    For,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MysqlClauseKw {
    Then,
    Do,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MysqlInnerBeginState {
    None,
    AfterBegin,
    AfterBeginNot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MysqlDeclareHandlerState {
    None,
    AfterDeclare,
    AfterAction,
    AfterHandler,
    ExpectCondStart,
    AfterSqlstate,
    AfterSqlstateValue,
    AfterNot,
    AfterCondItem,
    ReadingCondDigits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MysqlTopStartState {
    Start,
    AfterLeadingIdent { was_begin: bool, was_set: bool },
    AfterBeginNot,
    InSetStatementHeader,
    NotCompound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MysqlInnerSetStatementState {
    None,
    AfterSet,
    InHeader,
}

#[derive(Clone, Debug)]
struct MysqlCompoundTracker {
    stack: Vec<MysqlCompoundKind>,
    top_state: MysqlTopStartState,
    saw_top_label: bool,
    at_body_stmt_start: bool,
    inner_begin: MysqlInnerBeginState,
    inner_set_stmt: MysqlInnerSetStatementState,
    pending_inner_label: bool,
    pending_end_kind: Option<MysqlCompoundKind>,
    waiting_clause_kw: Option<MysqlClauseKw>,
    expr_case_depth: usize,
    in_repeat_until: bool,
    declare_handler: MysqlDeclareHandlerState,
}

impl MysqlCompoundTracker {
    fn new() -> Self {
        Self {
            stack: Vec::new(),
            top_state: MysqlTopStartState::Start,
            saw_top_label: false,
            at_body_stmt_start: false,
            inner_begin: MysqlInnerBeginState::None,
            inner_set_stmt: MysqlInnerSetStatementState::None,
            pending_inner_label: false,
            pending_end_kind: None,
            waiting_clause_kw: None,
            expr_case_depth: 0,
            in_repeat_until: false,
            declare_handler: MysqlDeclareHandlerState::None,
        }
    }

    fn is_in_compound(&self) -> bool {
        !self.stack.is_empty()
    }

    fn reset(&mut self) {
        self.stack.clear();
        self.top_state = MysqlTopStartState::Start;
        self.saw_top_label = false;
        self.at_body_stmt_start = false;
        self.inner_begin = MysqlInnerBeginState::None;
        self.inner_set_stmt = MysqlInnerSetStatementState::None;
        self.pending_inner_label = false;
        self.pending_end_kind = None;
        self.waiting_clause_kw = None;
        self.expr_case_depth = 0;
        self.in_repeat_until = false;
        self.declare_handler = MysqlDeclareHandlerState::None;
    }

    fn on_whitespace(&mut self) {
        if self.declare_handler == MysqlDeclareHandlerState::ReadingCondDigits {
            self.declare_handler = MysqlDeclareHandlerState::AfterCondItem;
        }
    }

    fn on_semicolon(&mut self) {
        if !self.is_in_compound() {
            return;
        }
        self.inner_begin = MysqlInnerBeginState::None;
        self.inner_set_stmt = MysqlInnerSetStatementState::None;
        self.pending_inner_label = false;
        self.pending_end_kind = None;
        self.waiting_clause_kw = None;
        self.expr_case_depth = 0;
        self.in_repeat_until = false;
        self.declare_handler = MysqlDeclareHandlerState::None;
        self.at_body_stmt_start = true;
    }

    fn on_quoted_ident(&mut self, paren_depth: usize) {
        if paren_depth != 0 {
            return;
        }
        if !self.is_in_compound() {
            self.top_state = match self.top_state {
                MysqlTopStartState::Start => MysqlTopStartState::AfterLeadingIdent {
                    was_begin: false,
                    was_set: false,
                },
                MysqlTopStartState::InSetStatementHeader => MysqlTopStartState::InSetStatementHeader,
                _ => MysqlTopStartState::NotCompound,
            };
            return;
        }
        if self.inner_set_stmt == MysqlInnerSetStatementState::InHeader {
            return;
        }
        self.inner_set_stmt = MysqlInnerSetStatementState::None;
        self.pending_end_kind = None;
        match self.inner_begin {
            MysqlInnerBeginState::AfterBegin => {
                self.stack.push(MysqlCompoundKind::Begin);
                self.inner_begin = MysqlInnerBeginState::None;
                self.at_body_stmt_start = true;
            }
            MysqlInnerBeginState::AfterBeginNot => {
                self.inner_begin = MysqlInnerBeginState::None;
                self.at_body_stmt_start = false;
            }
            MysqlInnerBeginState::None => {}
        }
        match self.declare_handler {
            MysqlDeclareHandlerState::ExpectCondStart => {
                self.declare_handler = MysqlDeclareHandlerState::AfterCondItem;
                return;
            }
            MysqlDeclareHandlerState::AfterCondItem
            | MysqlDeclareHandlerState::ReadingCondDigits => {
                self.declare_handler = MysqlDeclareHandlerState::None;
                self.at_body_stmt_start = true;
            }
            MysqlDeclareHandlerState::None => {}
            _ => {
                self.declare_handler = MysqlDeclareHandlerState::None;
                return;
            }
        }
        if self.at_body_stmt_start {
            self.pending_inner_label = true;
            self.at_body_stmt_start = false;
        }
    }

    fn on_literal_or_non_colon_punct(&mut self, ch: Option<char>, paren_depth: usize) {
        if paren_depth != 0 {
            return;
        }
        if !self.is_in_compound() {
            if self.top_state == MysqlTopStartState::InSetStatementHeader {
                return;
            }
            if ch == Some(':')
                && matches!(self.top_state, MysqlTopStartState::AfterLeadingIdent { .. })
                && !self.saw_top_label
            {
                self.saw_top_label = true;
                self.top_state = MysqlTopStartState::Start;
            } else {
                self.top_state = MysqlTopStartState::NotCompound;
            }
            return;
        }
        if ch == Some(':') && self.pending_inner_label {
            self.pending_inner_label = false;
            self.inner_set_stmt = MysqlInnerSetStatementState::None;
            self.at_body_stmt_start = true;
            return;
        }
        if self.inner_set_stmt == MysqlInnerSetStatementState::InHeader {
            return;
        }
        self.inner_set_stmt = MysqlInnerSetStatementState::None;
        self.pending_inner_label = false;
        self.pending_end_kind = None;
        match self.declare_handler {
            MysqlDeclareHandlerState::AfterSqlstate
            | MysqlDeclareHandlerState::AfterSqlstateValue
                if ch.is_none() =>
            {
                self.declare_handler = MysqlDeclareHandlerState::AfterCondItem;
                return;
            }
            MysqlDeclareHandlerState::ExpectCondStart
                if ch.is_some_and(|c| c.is_ascii_digit()) =>
            {
                self.declare_handler = MysqlDeclareHandlerState::ReadingCondDigits;
                return;
            }
            MysqlDeclareHandlerState::ReadingCondDigits
                if ch.is_some_and(|c| c.is_ascii_digit()) =>
            {
                return;
            }
            MysqlDeclareHandlerState::AfterCondItem
            | MysqlDeclareHandlerState::ReadingCondDigits
                if ch == Some(',') =>
            {
                self.declare_handler = MysqlDeclareHandlerState::ExpectCondStart;
                return;
            }
            MysqlDeclareHandlerState::None => {}
            _ => {
                self.declare_handler = MysqlDeclareHandlerState::None;
            }
        }
        match self.inner_begin {
            MysqlInnerBeginState::AfterBegin => {
                self.stack.push(MysqlCompoundKind::Begin);
                self.inner_begin = MysqlInnerBeginState::None;
            }
            MysqlInnerBeginState::AfterBeginNot | MysqlInnerBeginState::None => {
                self.inner_begin = MysqlInnerBeginState::None;
            }
        }
        self.at_body_stmt_start = false;
    }

    fn on_word(&mut self, word: &str, paren_depth: usize) {
        if paren_depth != 0 {
            return;
        }
        if !self.is_in_compound() {
            match self.top_state {
                MysqlTopStartState::Start => {
                    if word.eq_ignore_ascii_case("BEGIN") {
                        self.top_state = MysqlTopStartState::AfterLeadingIdent {
                            was_begin: true,
                            was_set: false,
                        };
                    } else if !self.saw_top_label && word.eq_ignore_ascii_case("SET") {
                        self.top_state = MysqlTopStartState::AfterLeadingIdent {
                            was_begin: false,
                            was_set: true,
                        };
                    } else if !self.saw_top_label && word.eq_ignore_ascii_case("IF") {
                        self.stack.push(MysqlCompoundKind::If);
                        self.waiting_clause_kw = Some(MysqlClauseKw::Then);
                        self.at_body_stmt_start = false;
                        self.top_state = MysqlTopStartState::NotCompound;
                    } else if !self.saw_top_label && word.eq_ignore_ascii_case("CASE") {
                        self.stack.push(MysqlCompoundKind::Case);
                        self.waiting_clause_kw = Some(MysqlClauseKw::Then);
                        self.at_body_stmt_start = false;
                        self.top_state = MysqlTopStartState::NotCompound;
                    } else if word.eq_ignore_ascii_case("LOOP") {
                        self.stack.push(MysqlCompoundKind::Loop);
                        self.at_body_stmt_start = true;
                        self.top_state = MysqlTopStartState::NotCompound;
                    } else if word.eq_ignore_ascii_case("WHILE") {
                        self.stack.push(MysqlCompoundKind::While);
                        self.waiting_clause_kw = Some(MysqlClauseKw::Do);
                        self.at_body_stmt_start = false;
                        self.top_state = MysqlTopStartState::NotCompound;
                    } else if word.eq_ignore_ascii_case("REPEAT") {
                        self.stack.push(MysqlCompoundKind::Repeat);
                        self.at_body_stmt_start = true;
                        self.top_state = MysqlTopStartState::NotCompound;
                    } else if word.eq_ignore_ascii_case("FOR") {
                        self.stack.push(MysqlCompoundKind::For);
                        self.waiting_clause_kw = Some(MysqlClauseKw::Do);
                        self.at_body_stmt_start = false;
                        self.top_state = MysqlTopStartState::NotCompound;
                    } else {
                        self.top_state = MysqlTopStartState::AfterLeadingIdent {
                            was_begin: false,
                            was_set: false,
                        };
                    }
                }
                MysqlTopStartState::AfterLeadingIdent {
                    was_begin: true, ..
                } if word.eq_ignore_ascii_case("NOT") => {
                    self.top_state = MysqlTopStartState::AfterBeginNot;
                }
                MysqlTopStartState::AfterLeadingIdent {
                    was_set: true, ..
                } if !self.saw_top_label && word.eq_ignore_ascii_case("STATEMENT") => {
                    self.top_state = MysqlTopStartState::InSetStatementHeader;
                }
                MysqlTopStartState::AfterBeginNot if word.eq_ignore_ascii_case("ATOMIC") => {
                    self.stack.push(MysqlCompoundKind::Begin);
                    self.at_body_stmt_start = true;
                    self.top_state = MysqlTopStartState::NotCompound;
                }
                MysqlTopStartState::InSetStatementHeader => {
                    if word.eq_ignore_ascii_case("FOR") {
                        self.saw_top_label = false;
                        self.top_state = MysqlTopStartState::Start;
                    }
                }
                _ => {
                    self.top_state = MysqlTopStartState::NotCompound;
                }
            }
            return;
        }

        if let Some(kind) = self.pending_end_kind {
            self.pending_end_kind = None;
            let matches_kind = match kind {
                MysqlCompoundKind::If => word.eq_ignore_ascii_case("IF"),
                MysqlCompoundKind::Case => word.eq_ignore_ascii_case("CASE"),
                MysqlCompoundKind::Loop => word.eq_ignore_ascii_case("LOOP"),
                MysqlCompoundKind::While => word.eq_ignore_ascii_case("WHILE"),
                MysqlCompoundKind::Repeat => word.eq_ignore_ascii_case("REPEAT"),
                MysqlCompoundKind::For => word.eq_ignore_ascii_case("FOR"),
                MysqlCompoundKind::Begin => false,
            };
            if matches_kind {
                self.stack.pop();
                self.at_body_stmt_start = false;
                return;
            }
        }

        match self.inner_begin {
            MysqlInnerBeginState::AfterBegin => {
                if word.eq_ignore_ascii_case("WORK") {
                    self.inner_begin = MysqlInnerBeginState::None;
                    self.at_body_stmt_start = false;
                    return;
                }
                self.stack.push(MysqlCompoundKind::Begin);
                self.at_body_stmt_start = true;
                if word.eq_ignore_ascii_case("NOT") {
                    self.inner_begin = MysqlInnerBeginState::AfterBeginNot;
                    return;
                }
                self.inner_begin = MysqlInnerBeginState::None;
            }
            MysqlInnerBeginState::AfterBeginNot => {
                self.inner_begin = MysqlInnerBeginState::None;
                if word.eq_ignore_ascii_case("ATOMIC") {
                    self.at_body_stmt_start = true;
                    return;
                }
                self.at_body_stmt_start = false;
            }
            MysqlInnerBeginState::None => {}
        }

        match self.inner_set_stmt {
            MysqlInnerSetStatementState::AfterSet => {
                if word.eq_ignore_ascii_case("STATEMENT") {
                    self.inner_set_stmt = MysqlInnerSetStatementState::InHeader;
                    self.pending_inner_label = false;
                    return;
                }
                self.inner_set_stmt = MysqlInnerSetStatementState::None;
            }
            MysqlInnerSetStatementState::InHeader => {
                if word.eq_ignore_ascii_case("FOR") {
                    self.inner_set_stmt = MysqlInnerSetStatementState::None;
                    self.at_body_stmt_start = true;
                }
                return;
            }
            MysqlInnerSetStatementState::None => {}
        }

        self.pending_inner_label = false;

        match self.declare_handler {
            MysqlDeclareHandlerState::None => {}
            MysqlDeclareHandlerState::AfterDeclare => {
                self.declare_handler = if word.eq_ignore_ascii_case("CONTINUE")
                    || word.eq_ignore_ascii_case("EXIT")
                    || word.eq_ignore_ascii_case("UNDO")
                {
                    MysqlDeclareHandlerState::AfterAction
                } else {
                    MysqlDeclareHandlerState::None
                };
                return;
            }
            MysqlDeclareHandlerState::AfterAction => {
                self.declare_handler = if word.eq_ignore_ascii_case("HANDLER") {
                    MysqlDeclareHandlerState::AfterHandler
                } else {
                    MysqlDeclareHandlerState::None
                };
                return;
            }
            MysqlDeclareHandlerState::AfterHandler => {
                self.declare_handler = if word.eq_ignore_ascii_case("FOR") {
                    MysqlDeclareHandlerState::ExpectCondStart
                } else {
                    MysqlDeclareHandlerState::None
                };
                return;
            }
            MysqlDeclareHandlerState::ExpectCondStart => {
                self.declare_handler = if word.eq_ignore_ascii_case("SQLSTATE") {
                    MysqlDeclareHandlerState::AfterSqlstate
                } else if word.eq_ignore_ascii_case("NOT") {
                    MysqlDeclareHandlerState::AfterNot
                } else {
                    MysqlDeclareHandlerState::AfterCondItem
                };
                return;
            }
            MysqlDeclareHandlerState::AfterSqlstate => {
                self.declare_handler = if word.eq_ignore_ascii_case("VALUE") {
                    MysqlDeclareHandlerState::AfterSqlstateValue
                } else {
                    MysqlDeclareHandlerState::None
                };
                return;
            }
            MysqlDeclareHandlerState::AfterSqlstateValue => {
                self.declare_handler = MysqlDeclareHandlerState::None;
                return;
            }
            MysqlDeclareHandlerState::AfterNot => {
                self.declare_handler = if word.eq_ignore_ascii_case("FOUND") {
                    MysqlDeclareHandlerState::AfterCondItem
                } else {
                    MysqlDeclareHandlerState::None
                };
                return;
            }
            MysqlDeclareHandlerState::AfterCondItem
            | MysqlDeclareHandlerState::ReadingCondDigits => {
                self.declare_handler = MysqlDeclareHandlerState::None;
                self.at_body_stmt_start = true;
            }
        }

        if let Some(expected) = self.waiting_clause_kw {
            if word.eq_ignore_ascii_case("CASE") {
                self.expr_case_depth += 1;
                return;
            }
            if word.eq_ignore_ascii_case("END") && self.expr_case_depth > 0 {
                self.expr_case_depth -= 1;
                return;
            }
            let reached = self.expr_case_depth == 0
                && match expected {
                    MysqlClauseKw::Then => word.eq_ignore_ascii_case("THEN"),
                    MysqlClauseKw::Do => word.eq_ignore_ascii_case("DO"),
                };
            if reached {
                self.waiting_clause_kw = None;
                self.at_body_stmt_start = true;
            }
            return;
        }

        if self.in_repeat_until {
            if word.eq_ignore_ascii_case("CASE") {
                self.expr_case_depth += 1;
                return;
            }
            if word.eq_ignore_ascii_case("END") {
                if self.expr_case_depth > 0 {
                    self.expr_case_depth -= 1;
                } else {
                    self.in_repeat_until = false;
                    self.pending_end_kind = Some(MysqlCompoundKind::Repeat);
                    self.at_body_stmt_start = false;
                }
            }
            return;
        }

        if self.at_body_stmt_start {
            if word.eq_ignore_ascii_case("END") {
                match self.stack.last().copied() {
                    Some(MysqlCompoundKind::Begin) => {
                        self.stack.pop();
                    }
                    Some(kind) => {
                        self.pending_end_kind = Some(kind);
                    }
                    None => {}
                }
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("BEGIN") {
                self.inner_begin = MysqlInnerBeginState::AfterBegin;
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("IF") {
                self.stack.push(MysqlCompoundKind::If);
                self.waiting_clause_kw = Some(MysqlClauseKw::Then);
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("CASE") {
                self.stack.push(MysqlCompoundKind::Case);
                self.waiting_clause_kw = Some(MysqlClauseKw::Then);
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("LOOP") {
                self.stack.push(MysqlCompoundKind::Loop);
                self.at_body_stmt_start = true;
                return;
            }
            if word.eq_ignore_ascii_case("WHILE") {
                self.stack.push(MysqlCompoundKind::While);
                self.waiting_clause_kw = Some(MysqlClauseKw::Do);
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("REPEAT") {
                self.stack.push(MysqlCompoundKind::Repeat);
                self.at_body_stmt_start = true;
                return;
            }
            if word.eq_ignore_ascii_case("FOR") {
                self.stack.push(MysqlCompoundKind::For);
                self.waiting_clause_kw = Some(MysqlClauseKw::Do);
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("ELSEIF")
                && self.stack.last() == Some(&MysqlCompoundKind::If)
            {
                self.waiting_clause_kw = Some(MysqlClauseKw::Then);
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("WHEN")
                && self.stack.last() == Some(&MysqlCompoundKind::Case)
            {
                self.waiting_clause_kw = Some(MysqlClauseKw::Then);
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("ELSE")
                && matches!(
                    self.stack.last(),
                    Some(MysqlCompoundKind::If | MysqlCompoundKind::Case)
                )
            {
                return;
            }
            if word.eq_ignore_ascii_case("UNTIL")
                && self.stack.last() == Some(&MysqlCompoundKind::Repeat)
            {
                self.in_repeat_until = true;
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("DECLARE") {
                self.declare_handler = MysqlDeclareHandlerState::AfterDeclare;
                self.at_body_stmt_start = false;
                return;
            }
            if word.eq_ignore_ascii_case("SET") {
                self.inner_set_stmt = MysqlInnerSetStatementState::AfterSet;
            }
            self.pending_inner_label = true;
            self.at_body_stmt_start = false;
        }
    }
}

fn starts_as_mariadb_compound_stmt(sql: &str, mode: MysqlQuoteMode) -> bool {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let mut tracker = MysqlCompoundTracker::new();
    let mut paren_depth = 0usize;
    let allow_sq_bs = mode.allow_single_quote_backslash();
    let allow_dq_bs = mode.allow_double_quote_backslash();
    let allow_bracket = mode.allow_bracket_quotes();

    while i < len {
        match state {
            ScanState::Normal => {
                let ch = sql[i..].chars().next().unwrap_or('\0');
                if bytes[i] == b'\'' {
                    tracker.on_literal_or_non_colon_punct(None, paren_depth);
                    state = ScanState::SingleQuote;
                    i += 1;
                } else if bytes[i] == b'"' {
                    if mode.ansi_quotes {
                        tracker.on_quoted_ident(paren_depth);
                    } else {
                        tracker.on_literal_or_non_colon_punct(None, paren_depth);
                    }
                    state = ScanState::DoubleQuote;
                    i += 1;
                } else if bytes[i] == b'`' {
                    tracker.on_quoted_ident(paren_depth);
                    state = ScanState::BacktickQuote;
                    i += 1;
                } else if allow_bracket && bytes[i] == b'[' {
                    tracker.on_quoted_ident(paren_depth);
                    state = ScanState::BracketQuote;
                    i += 1;
                } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
                    tracker.on_whitespace();
                    state = ScanState::LineComment;
                    i += 2;
                } else if bytes[i] == b'#' {
                    tracker.on_whitespace();
                    state = ScanState::LineComment;
                    i += 1;
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    tracker.on_whitespace();
                    state = ScanState::BlockComment(1);
                    i += 2;
                } else if bytes[i] == b';' {
                    return false;
                } else if is_ident_start_for_engine(DbEngine::Mysql, ch) {
                    let word_start = i;
                    i += ch.len_utf8();
                    while i < len {
                        let next_ch = sql[i..].chars().next().unwrap_or('\0');
                        if !is_ident_continue_for_engine(DbEngine::Mysql, next_ch) {
                            break;
                        }
                        i += next_ch.len_utf8();
                    }
                    tracker.on_word(&sql[word_start..i], paren_depth);
                    if tracker.is_in_compound() {
                        return true;
                    }
                    if tracker.top_state == MysqlTopStartState::NotCompound {
                        return false;
                    }
                } else if is_sql_whitespace(DbEngine::Mysql, ch) {
                    tracker.on_whitespace();
                    i += ch.len_utf8();
                } else if ch == ':' && i + 1 < len && bytes[i + 1] == b'=' {
                    tracker.on_literal_or_non_colon_punct(None, paren_depth);
                    if tracker.top_state == MysqlTopStartState::NotCompound {
                        return false;
                    }
                    i += 2;
                } else {
                    if ch == '(' {
                        tracker.on_literal_or_non_colon_punct(Some('('), paren_depth);
                        paren_depth += 1;
                    } else if ch == ')' {
                        paren_depth = paren_depth.saturating_sub(1);
                        tracker.on_literal_or_non_colon_punct(Some(')'), paren_depth);
                    } else {
                        tracker.on_literal_or_non_colon_punct(Some(ch), paren_depth);
                    }
                    if tracker.top_state == MysqlTopStartState::NotCompound {
                        return false;
                    }
                    i += ch.len_utf8();
                }
            }
            ScanState::SingleQuote => {
                if allow_sq_bs && bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(sql, i);
                    }
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::DoubleQuote => {
                if allow_dq_bs && bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(sql, i);
                    }
                } else if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::BacktickQuote => {
                if bytes[i] == b'`' {
                    if i + 1 < len && bytes[i + 1] == b'`' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::BracketQuote => {
                if bytes[i] == b']' {
                    if i + 1 < len && bytes[i + 1] == b']' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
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
                    state = ScanState::Normal;
                    i += 2;
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::EscapeSingleQuote | ScanState::PlainSingleQuote => {
                i += char_len_at(sql, i);
            }
        }
    }
    tracker.is_in_compound()
}

fn split_mysql_semicolons_ignoring_compound(sql: &str, mode: MysqlQuoteMode) -> Vec<String> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let allow_sq_bs = mode.allow_single_quote_backslash();
    let allow_dq_bs = mode.allow_double_quote_backslash();
    let allow_bracket = mode.allow_bracket_quotes();

    while i < len {
        match state {
            ScanState::Normal => {
                if bytes[i] == b'\'' {
                    state = ScanState::SingleQuote;
                    i += 1;
                } else if bytes[i] == b'"' {
                    state = ScanState::DoubleQuote;
                    i += 1;
                } else if bytes[i] == b'`' {
                    state = ScanState::BacktickQuote;
                    i += 1;
                } else if allow_bracket && bytes[i] == b'[' {
                    state = ScanState::BracketQuote;
                    i += 1;
                } else if is_dash_comment_start(DbEngine::Mysql, sql, i) {
                    state = ScanState::LineComment;
                    i += 2;
                } else if bytes[i] == b'#' {
                    state = ScanState::LineComment;
                    i += 1;
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    state = ScanState::BlockComment(1);
                    i += 2;
                } else if bytes[i] == b';' {
                    let trimmed = trim_sql_whitespace_for_engine(DbEngine::Mysql, &sql[start..i]);
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_owned());
                    }
                    i += 1;
                    start = i;
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::SingleQuote => {
                if allow_sq_bs && bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(sql, i);
                    }
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::DoubleQuote => {
                if allow_dq_bs && bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(sql, i);
                    }
                } else if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::BacktickQuote => {
                if bytes[i] == b'`' {
                    if i + 1 < len && bytes[i + 1] == b'`' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::BracketQuote => {
                if bytes[i] == b']' {
                    if i + 1 < len && bytes[i + 1] == b']' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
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
                    state = ScanState::Normal;
                    i += 2;
                } else {
                    i += char_len_at(sql, i);
                }
            }
            ScanState::EscapeSingleQuote | ScanState::PlainSingleQuote => {
                i += char_len_at(sql, i);
            }
        }
    }
    if start < len {
        let trimmed = trim_sql_whitespace_for_engine(DbEngine::Mysql, &sql[start..]);
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn find_mariadb_clause_kw_end(
    sql: &str,
    start: usize,
    mode: MysqlQuoteMode,
    target_kw: &str,
    stop_after_end_repeat: bool,
) -> Option<usize> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut paren_depth = 0usize;
    let mut expr_case_depth = 0usize;
    let mut pending_end_repeat = false;
    let allow_sq_bs = mode.allow_single_quote_backslash();
    let allow_dq_bs = mode.allow_double_quote_backslash();
    let allow_bracket = mode.allow_bracket_quotes();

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
            pending_end_repeat = false;
            i = skip_quoted_bytes(sql, i, b'\'', allow_sq_bs);
        } else if bytes[i] == b'"' {
            pending_end_repeat = false;
            i = skip_quoted_bytes(sql, i, b'"', allow_dq_bs);
        } else if bytes[i] == b'`' {
            pending_end_repeat = false;
            i = skip_quoted_bytes(sql, i, b'`', false);
        } else if allow_bracket && bytes[i] == b'[' {
            pending_end_repeat = false;
            i = read_bracket_raw(sql, i, true).0;
        } else if bytes[i] == b'(' {
            pending_end_repeat = false;
            paren_depth += 1;
            i += 1;
        } else if bytes[i] == b')' {
            pending_end_repeat = false;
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
            if paren_depth != 0 {
                continue;
            }
            let word = &sql[word_start..i];
            if stop_after_end_repeat {
                if pending_end_repeat {
                    if word.eq_ignore_ascii_case("REPEAT") {
                        return Some(i);
                    }
                    pending_end_repeat = false;
                }
                if word.eq_ignore_ascii_case("CASE") {
                    expr_case_depth += 1;
                } else if word.eq_ignore_ascii_case("END") {
                    if expr_case_depth > 0 {
                        expr_case_depth -= 1;
                    } else {
                        pending_end_repeat = true;
                    }
                }
            } else if word.eq_ignore_ascii_case("CASE") {
                expr_case_depth += 1;
            } else if word.eq_ignore_ascii_case("END") && expr_case_depth > 0 {
                expr_case_depth -= 1;
            } else if expr_case_depth == 0 && word.eq_ignore_ascii_case(target_kw) {
                return Some(i);
            }
        } else {
            pending_end_repeat = false;
            i += ch.len_utf8();
        }
    }
    None
}

fn strip_mariadb_compound_segment_prefix(mut seg: &str, mode: MysqlQuoteMode) -> Option<&str> {
    let allow_dq_bs = mode.allow_double_quote_backslash();
    let allow_bracket = mode.allow_bracket_quotes();

    loop {
        let start = skip_mysql_ws_and_comments_idx(seg, 0);
        seg = trim_sql_whitespace_for_engine(DbEngine::Mysql, &seg[start..]);
        if seg.is_empty() {
            return None;
        }
        if let Some(after_set) = strip_all_mariadb_set_statement_prefixes(seg, mode) {
            seg = after_set;
            continue;
        }
        let bytes = seg.as_bytes();
        let label_end = if bytes[0] == b'`' {
            let (after, _, closed) = read_quoted_raw(seg, 0, b'`', false);
            closed.then_some(after)
        } else if mode.ansi_quotes && bytes[0] == b'"' {
            let (after, _, closed) = read_quoted_raw(seg, 0, b'"', allow_dq_bs);
            closed.then_some(after)
        } else if allow_bracket && bytes[0] == b'[' {
            let (after, _, closed) = read_bracket_raw(seg, 0, true);
            closed.then_some(after)
        } else if seg.chars().next().is_some_and(|c| is_ident_start_for_engine(DbEngine::Mysql, c))
        {
            let mut end = seg.chars().next().map_or(0, char::len_utf8);
            while end < seg.len() {
                let nc = seg[end..].chars().next().unwrap_or('\0');
                if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                    break;
                }
                end += nc.len_utf8();
            }
            Some(end)
        } else {
            None
        };
        if let Some(id_end) = label_end {
            let after_ws = skip_mysql_ws_and_comments_idx(seg, id_end);
            if after_ws < bytes.len()
                && bytes[after_ws] == b':'
                && bytes.get(after_ws + 1) != Some(&b'=')
            {
                seg = &seg[after_ws + 1..];
                continue;
            }
        }

        let ch = seg.chars().next()?;
        if !is_ident_start_for_engine(DbEngine::Mysql, ch) {
            return Some(seg);
        }
        let mut end1 = ch.len_utf8();
        while end1 < seg.len() {
            let nc = seg[end1..].chars().next().unwrap_or('\0');
            if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                break;
            }
            end1 += nc.len_utf8();
        }
        let w1 = &seg[..end1];

        if w1.eq_ignore_ascii_case("BEGIN") {
            let after_ws1 = skip_mysql_ws_and_comments_idx(seg, end1);
            if let Some(ch2) = seg[after_ws1..].chars().next()
                && is_ident_start_for_engine(DbEngine::Mysql, ch2)
            {
                let mut end2 = after_ws1 + ch2.len_utf8();
                while end2 < seg.len() {
                    let nc = seg[end2..].chars().next().unwrap_or('\0');
                    if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                        break;
                    }
                    end2 += nc.len_utf8();
                }
                let w2 = &seg[after_ws1..end2];
                if w2.eq_ignore_ascii_case("WORK") {
                    return Some(seg);
                }
                if w2.eq_ignore_ascii_case("NOT") {
                    let after_ws2 = skip_mysql_ws_and_comments_idx(seg, end2);
                    if let Some(ch3) = seg[after_ws2..].chars().next()
                        && is_ident_start_for_engine(DbEngine::Mysql, ch3)
                    {
                        let mut end3 = after_ws2 + ch3.len_utf8();
                        while end3 < seg.len() {
                            let nc = seg[end3..].chars().next().unwrap_or('\0');
                            if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                                break;
                            }
                            end3 += nc.len_utf8();
                        }
                        if seg[after_ws2..end3].eq_ignore_ascii_case("ATOMIC") {
                            seg = &seg[end3..];
                            continue;
                        }
                    }
                }
            }
            seg = &seg[end1..];
            continue;
        }

        if w1.eq_ignore_ascii_case("ELSE")
            || w1.eq_ignore_ascii_case("LOOP")
            || w1.eq_ignore_ascii_case("REPEAT")
        {
            seg = &seg[end1..];
            continue;
        }

        if w1.eq_ignore_ascii_case("IF")
            || w1.eq_ignore_ascii_case("ELSEIF")
            || w1.eq_ignore_ascii_case("CASE")
            || w1.eq_ignore_ascii_case("WHEN")
        {
            let Some(after_then) = find_mariadb_clause_kw_end(seg, end1, mode, "THEN", false) else {
                return Some(seg);
            };
            seg = &seg[after_then..];
            continue;
        }

        if w1.eq_ignore_ascii_case("WHILE") || w1.eq_ignore_ascii_case("FOR") {
            let Some(after_do) = find_mariadb_clause_kw_end(seg, end1, mode, "DO", false) else {
                return Some(seg);
            };
            seg = &seg[after_do..];
            continue;
        }

        if w1.eq_ignore_ascii_case("UNTIL") {
            if let Some(after_repeat) = find_mariadb_clause_kw_end(seg, end1, mode, "", true) {
                let tail = &seg[after_repeat..];
                let after_ws = skip_mysql_ws_and_comments_idx(tail, 0);
                let rem = trim_sql_whitespace_for_engine(DbEngine::Mysql, &tail[after_ws..]);
                if rem.is_empty() || is_single_ident_tail(rem, mode) {
                    return None;
                }
            }
            return Some(seg);
        }

        if w1.eq_ignore_ascii_case("END") {
            let mut pos = skip_mysql_ws_and_comments_idx(seg, end1);
            if let Some(ch2) = seg[pos..].chars().next()
                && is_ident_start_for_engine(DbEngine::Mysql, ch2)
            {
                let mut end2 = pos + ch2.len_utf8();
                while end2 < seg.len() {
                    let nc = seg[end2..].chars().next().unwrap_or('\0');
                    if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                        break;
                    }
                    end2 += nc.len_utf8();
                }
                let w2 = &seg[pos..end2];
                if matches!(
                    w2.to_ascii_uppercase().as_str(),
                    "IF" | "CASE" | "LOOP" | "WHILE" | "REPEAT" | "FOR"
                ) {
                    pos = skip_mysql_ws_and_comments_idx(seg, end2);
                }
            }
            let rem = trim_sql_whitespace_for_engine(DbEngine::Mysql, &seg[pos..]);
            if rem.is_empty() || is_single_ident_tail(rem, mode) {
                return None;
            }
            return Some(seg);
        }

        if w1.eq_ignore_ascii_case("DECLARE")
            && let Some(after_handler) = find_declare_handler_body_start(seg, end1, mode)
        {
            seg = &seg[after_handler..];
            continue;
        }

        return Some(seg);
    }
}

fn read_mysql_word_at(sql: &str, pos: usize) -> Option<(&str, usize)> {
    let ch = sql[pos..].chars().next()?;
    if !is_ident_start_for_engine(DbEngine::Mysql, ch) {
        return None;
    }
    let len = sql.len();
    let mut end = pos + ch.len_utf8();
    while end < len {
        let nc = sql[end..].chars().next().unwrap_or('\0');
        if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
            break;
        }
        end += nc.len_utf8();
    }
    Some((&sql[pos..end], end))
}

fn is_single_ident_tail(rem: &str, mode: MysqlQuoteMode) -> bool {
    let bytes = rem.as_bytes();
    let end = if bytes[0] == b'`' {
        let (after, _, closed) = read_quoted_raw(rem, 0, b'`', false);
        if !closed {
            return false;
        }
        after
    } else if mode.ansi_quotes && bytes[0] == b'"' {
        let (after, _, closed) =
            read_quoted_raw(rem, 0, b'"', mode.allow_double_quote_backslash());
        if !closed {
            return false;
        }
        after
    } else if mode.allow_bracket_quotes() && bytes[0] == b'[' {
        let (after, _, closed) = read_bracket_raw(rem, 0, true);
        if !closed {
            return false;
        }
        after
    } else if rem.chars().next().is_some_and(|c| is_ident_start_for_engine(DbEngine::Mysql, c)) {
        let mut e = rem.chars().next().map_or(0, char::len_utf8);
        while e < rem.len() {
            let nc = rem[e..].chars().next().unwrap_or('\0');
            if !is_ident_continue_for_engine(DbEngine::Mysql, nc) {
                break;
            }
            e += nc.len_utf8();
        }
        e
    } else {
        return false;
    };
    let tail = skip_mysql_ws_and_comments_idx(rem, end);
    trim_sql_whitespace_for_engine(DbEngine::Mysql, &rem[tail..]).is_empty()
}

fn find_declare_handler_body_start(
    sql: &str,
    after_declare_pos: usize,
    mode: MysqlQuoteMode,
) -> Option<usize> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = skip_mysql_ws_and_comments_idx(sql, after_declare_pos);
    let (action, next_action) = read_mysql_word_at(sql, i)?;
    if !action.eq_ignore_ascii_case("CONTINUE")
        && !action.eq_ignore_ascii_case("EXIT")
        && !action.eq_ignore_ascii_case("UNDO")
    {
        return None;
    }
    i = skip_mysql_ws_and_comments_idx(sql, next_action);
    let (kw_handler, next_handler) = read_mysql_word_at(sql, i)?;
    if !kw_handler.eq_ignore_ascii_case("HANDLER") {
        return None;
    }
    i = skip_mysql_ws_and_comments_idx(sql, next_handler);
    let (kw_for, next_for) = read_mysql_word_at(sql, i)?;
    if !kw_for.eq_ignore_ascii_case("FOR") {
        return None;
    }
    i = next_for;

    let allow_sq_bs = mode.allow_single_quote_backslash();
    let allow_dq_bs = mode.allow_double_quote_backslash();
    let allow_bracket = mode.allow_bracket_quotes();

    loop {
        i = skip_mysql_ws_and_comments_idx(sql, i);
        if i >= len {
            return None;
        }
        if bytes[i].is_ascii_digit() {
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
        } else if bytes[i] == b'`' {
            let (after, _, closed) = read_quoted_raw(sql, i, b'`', false);
            if !closed {
                return None;
            }
            i = after;
        } else if mode.ansi_quotes && bytes[i] == b'"' {
            let (after, _, closed) = read_quoted_raw(sql, i, b'"', allow_dq_bs);
            if !closed {
                return None;
            }
            i = after;
        } else if allow_bracket && bytes[i] == b'[' {
            let (after, _, closed) = read_bracket_raw(sql, i, true);
            if !closed {
                return None;
            }
            i = after;
        } else if let Some((w, next_w)) = read_mysql_word_at(sql, i) {
            if w.eq_ignore_ascii_case("SQLSTATE") {
                let mut k = skip_mysql_ws_and_comments_idx(sql, next_w);
                if let Some((v, next_v)) = read_mysql_word_at(sql, k)
                    && v.eq_ignore_ascii_case("VALUE")
                {
                    k = skip_mysql_ws_and_comments_idx(sql, next_v);
                }
                if k >= len || (bytes[k] != b'\'' && !(!mode.ansi_quotes && bytes[k] == b'"')) {
                    return None;
                }
                let quote = bytes[k];
                let allow_bs = if quote == b'\'' { allow_sq_bs } else { allow_dq_bs };
                let (after, _, closed) = read_quoted_raw(sql, k, quote, allow_bs);
                if !closed {
                    return None;
                }
                i = after;
            } else if w.eq_ignore_ascii_case("NOT") {
                let k = skip_mysql_ws_and_comments_idx(sql, next_w);
                let (f, next_f) = read_mysql_word_at(sql, k)?;
                if !f.eq_ignore_ascii_case("FOUND") {
                    return None;
                }
                i = next_f;
            } else {
                i = next_w;
            }
        } else {
            return None;
        }

        i = skip_mysql_ws_and_comments_idx(sql, i);
        if bytes.get(i) == Some(&b',') {
            i += 1;
        } else {
            return (i < len).then_some(i);
        }
    }
}

pub(crate) fn extract_mariadb_compound_inner_statements(
    sql: &str,
    mode: MysqlQuoteMode,
) -> Option<Vec<String>> {
    if !starts_as_mariadb_compound_stmt(sql, mode) {
        return None;
    }
    let segments = split_mysql_semicolons_ignoring_compound(sql, mode);
    let mut inner = Vec::new();
    for seg in segments {
        if let Some(stripped) = strip_mariadb_compound_segment_prefix(&seg, mode)
            && !stripped.is_empty()
        {
            inner.push(stripped.to_owned());
        }
    }
    Some(inner)
}

fn trailing_backslash_count(bytes: &[u8]) -> usize {
    bytes.iter().rev().take_while(|&&b| b == b'\\').count()
}

fn pg_escape_string_closing_suffix(lit_body: &str) -> String {
    let bytes = lit_body.as_bytes();
    let len = bytes.len();
    if trailing_backslash_count(bytes) % 2 == 1 {
        return " '".to_owned();
    }

    let mut hex_start = len;
    while hex_start > 0 && bytes[hex_start - 1].is_ascii_hexdigit() {
        hex_start -= 1;
    }
    let hex_len = len - hex_start;

    if hex_start > 0 && trailing_backslash_count(&bytes[..hex_start - 1]) % 2 == 1 {
        match bytes[hex_start - 1] {
            b'u' if hex_len < 4 => return format!("{}1'", "0".repeat(4 - hex_len - 1)),
            b'U' if hex_len < 8 => return format!("{}1'", "0".repeat(8 - hex_len - 1)),
            b'x' if hex_len == 0 => return "41'".to_owned(),
            b'x' if hex_len == 1 && bytes[hex_start] == b'0' => return "1'".to_owned(),
            _ => {}
        }
    }

    if hex_len > 0
        && hex_len <= 2
        && bytes[hex_start..].iter().all(|&b| b == b'0')
        && trailing_backslash_count(&bytes[..hex_start]) % 2 == 1
    {
        return "1'".to_owned();
    }

    let mut run_bytes = Vec::new();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'\\' {
            if let Some((byte, end)) = parse_pg_byte_escape(bytes, i) {
                run_bytes.push(byte);
                i = end;
            } else {
                run_bytes.clear();
                i += 1;
                if i < len {
                    i += char_len_at(lit_body, i);
                }
            }
        } else {
            run_bytes.clear();
            i += char_len_at(lit_body, i);
        }
    }
    if !run_bytes.is_empty()
        && !run_bytes.contains(&0)
        && let Err(err) = std::str::from_utf8(&run_bytes)
        && err.error_len().is_none()
    {
        let tail = &run_bytes[err.valid_up_to()..];
        let conts = match tail[0] {
            0xC2..=0xDF => "\\x80",
            0xE0 => {
                if tail.len() == 1 {
                    "\\xA0\\x80"
                } else {
                    "\\x80"
                }
            }
            0xE1..=0xEF => {
                if tail.len() == 1 {
                    "\\x80\\x80"
                } else {
                    "\\x80"
                }
            }
            0xF0 => match tail.len() {
                1 => "\\x90\\x80\\x80",
                2 => "\\x80\\x80",
                _ => "\\x80",
            },
            0xF1..=0xF4 => match tail.len() {
                1 => "\\x80\\x80\\x80",
                2 => "\\x80\\x80",
                _ => "\\x80",
            },
            _ => "",
        };
        if !conts.is_empty() {
            return format!("{conts}'");
        }
    }

    " '".to_owned()
}

fn pg_unicode_string_closing_suffix(lit_body: &str) -> String {
    let bytes = lit_body.as_bytes();
    let len = bytes.len();
    let mut hex_start = len;
    while hex_start > 0 && bytes[hex_start - 1].is_ascii_hexdigit() {
        hex_start -= 1;
    }
    let hex_len = len - hex_start;

    if hex_start > 0
        && bytes[hex_start - 1] == b'+'
        && trailing_backslash_count(&bytes[..hex_start - 1]) % 2 == 1
        && hex_len < 6
    {
        return format!("{}1'", "0".repeat(6 - hex_len - 1));
    }
    if trailing_backslash_count(&bytes[..hex_start]) % 2 == 1 && hex_len < 4 {
        return format!("{}1'", "0".repeat(4 - hex_len - 1));
    }

    " '".to_owned()
}

struct PgUnfinishedTail {
    start_byte: usize,
    closing_suffix: String,
}

struct SplitScanResult {
    statements: Vec<SqlStatement>,
    unclosed: bool,
    saw_escaped_quote: bool,
    dyn_offset: Option<usize>,
    next_pg_mode: Option<PostgresSessionMode>,
    pg_unfinished_tail: Option<PgUnfinishedTail>,
    tail_undelimited: bool,
}

fn split_statements_with_opts(
    input: &str,
    engine: DbEngine,
    mode: MysqlQuoteMode,
    pg_mode: &PostgresSessionMode,
    track_inline_sql_mode: bool,
    active_pg_known: bool,
) -> SplitScanResult {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut stmt_start = 0usize;
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let mut dollar_tag: Option<String> = None;
    let mut pg_quote_body_start = 0usize;
    let mut pg_plain_quote_is_unicode = false;
    let mut saw_escaped_quote = false;
    let mut active_mode = mode;
    let mut pg_scs = PgScsTracker::from_mode_with_known_active(pg_mode, active_pg_known);

    let allow_backtick = matches!(engine, DbEngine::Mysql | DbEngine::Sqlite);
    let mut allow_bracket_quote =
        engine == DbEngine::Sqlite || (engine == DbEngine::Mysql && active_mode.allow_bracket_quotes());
    let allow_hash_comment = engine == DbEngine::Mysql;
    let mut allow_single_quote_backslash = (engine == DbEngine::Mysql
        && active_mode.allow_single_quote_backslash())
        || (engine == DbEngine::Postgres && !pg_mode.standard_conforming_strings);
    let mut allow_double_quote_backslash =
        engine == DbEngine::Mysql && active_mode.allow_double_quote_backslash();
    let allow_dollar_quote = engine == DbEngine::Postgres;
    let allow_escape_string = engine == DbEngine::Postgres;
    let allow_nested_block_comments = engine == DbEngine::Postgres;
    let line_comment_ends_on_cr = engine == DbEngine::Postgres;

    let mut stmt_words: Vec<String> = Vec::new();
    let mut in_compound_body = false;
    let mut at_body_stmt_start = false;
    let mut prev_word_was_begin = false;
    let mut paren_depth = 0usize;
    let mut seen_pg_routine_sig = false;
    let mut escape_cont = EscapeContinuation::None;
    let mut mysql_exec_depth = 0usize;
    let mut mysql_comment_policy = active_mode
        .server_version
        .map_or(MysqlCommentPolicy::UnconditionalOnly, MysqlCommentPolicy::server);
    let mut mysql_compound = MysqlCompoundTracker::new();

    while i < len {
        if let Some(ref tag) = dollar_tag {
            if bytes[i] == b'$' && input[i..].starts_with(tag.as_str()) {
                i += tag.len();
                dollar_tag = None;
            } else {
                i += char_len_at(input, i);
            }
            continue;
        }

        match state {
            ScanState::Normal => {
                let ch = input[i..].chars().next().unwrap_or('\0');
                if bytes[i] == b'\'' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_literal_or_non_colon_punct(None, paren_depth);
                    }
                    state = if allow_escape_string && escape_cont == EscapeContinuation::AfterNewline {
                        ScanState::EscapeSingleQuote
                    } else if allow_escape_string
                        && escape_cont == EscapeContinuation::PlainAfterNewline
                    {
                        ScanState::PlainSingleQuote
                    } else {
                        ScanState::SingleQuote
                    };
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                    pg_quote_body_start = i;
                } else if allow_escape_string
                    && (bytes[i] == b'E' || bytes[i] == b'e')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(engine, input, i)
                {
                    state = ScanState::EscapeSingleQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 2;
                    pg_quote_body_start = i;
                } else if allow_escape_string
                    && (bytes[i] == b'U' || bytes[i] == b'u')
                    && i + 2 < len
                    && bytes[i + 1] == b'&'
                    && bytes[i + 2] == b'\''
                    && !preceded_by_ident(engine, input, i)
                {
                    state = ScanState::PlainSingleQuote;
                    pg_plain_quote_is_unicode = true;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 3;
                    pg_quote_body_start = i;
                } else if allow_escape_string
                    && matches!(bytes[i], b'X' | b'x' | b'B' | b'b')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(engine, input, i)
                {
                    state = ScanState::PlainSingleQuote;
                    pg_plain_quote_is_unicode = false;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 2;
                    pg_quote_body_start = i;
                } else if bytes[i] == b'"' {
                    if engine == DbEngine::Mysql {
                        if active_mode.ansi_quotes {
                            mysql_compound.on_quoted_ident(paren_depth);
                        } else {
                            mysql_compound.on_literal_or_non_colon_punct(None, paren_depth);
                        }
                    }
                    state = ScanState::DoubleQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if allow_backtick && bytes[i] == b'`' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_quoted_ident(paren_depth);
                    }
                    state = ScanState::BacktickQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if allow_bracket_quote && bytes[i] == b'[' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_quoted_ident(paren_depth);
                    }
                    state = ScanState::BracketQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if is_dash_comment_start(engine, input, i) {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    state = ScanState::LineComment;
                    i += 2;
                } else if allow_hash_comment && bytes[i] == b'#' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    state = ScanState::LineComment;
                    i += 1;
                } else if mysql_exec_depth > 0 && i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    escape_cont = EscapeContinuation::None;
                    mysql_exec_depth -= 1;
                    i += 2;
                } else if engine == DbEngine::Mysql
                    && let Some(header) =
                        parse_mysql_exec_comment_header(&input[i..], mysql_comment_policy.lexer())
                {
                    mysql_compound.on_whitespace();
                    escape_cont = EscapeContinuation::None;
                    if mysql_comment_policy.should_unwrap(header) {
                        i += mysql_comment_policy.unwrap_prefix_len(header);
                        mysql_exec_depth += 1;
                    } else {
                        i = skip_mysql_block_comment_body(
                            input,
                            i + header.prefix_len,
                            mysql_comment_policy.inactive_comment_allows_nested(header),
                        );
                    }
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    escape_cont = EscapeContinuation::None;
                    state = ScanState::BlockComment(1);
                    i += 2;
                } else if allow_dollar_quote
                    && bytes[i] == b'$'
                    && !preceded_by_ident(engine, input, i)
                    && let Some(tag) = parse_dollar_tag(&input[i..])
                {
                    i += tag.len();
                    dollar_tag = Some(tag.to_owned());
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                } else if bytes[i] == b';' {
                    escape_cont = EscapeContinuation::None;
                    let inside_mysql_compound =
                        engine == DbEngine::Mysql && mysql_compound.is_in_compound();
                    if in_compound_body || inside_mysql_compound || mysql_exec_depth > 0 {
                        i += 1;
                        prev_word_was_begin = false;
                        at_body_stmt_start = in_compound_body;
                        if inside_mysql_compound {
                            mysql_compound.on_semicolon();
                        }
                    } else if engine == DbEngine::Postgres && paren_depth > 0 && is_pg_rule_header(&stmt_words) {
                        i += 1;
                        prev_word_was_begin = false;
                    } else {
                        let prev_len = out.len();
                        push_trimmed_statement(input, stmt_start, i, engine, &mut out);
                        let emitted_stmt = out.len() > prev_len;
                        i += 1;
                        stmt_start = i;
                        stmt_words.clear();
                        in_compound_body = false;
                        at_body_stmt_start = false;
                        prev_word_was_begin = false;
                        paren_depth = 0;
                        seen_pg_routine_sig = false;
                        if engine == DbEngine::Mysql {
                            mysql_compound.reset();
                        }
                        if emitted_stmt
                            && track_inline_sql_mode
                            && engine == DbEngine::Mysql
                            && let Some(last_stmt) = out.last()
                        {
                            match parse_inline_mysql_set_sql_mode(
                                &last_stmt.sql,
                                active_mode,
                                ConditionalCommentModePolicy::IgnoreConditional,
                            ) {
                                MysqlSqlModeTransition::Known(next_mode) => {
                                    active_mode = next_mode;
                                    allow_single_quote_backslash =
                                        next_mode.allow_single_quote_backslash();
                                    allow_double_quote_backslash =
                                        next_mode.allow_double_quote_backslash();
                                    allow_bracket_quote = next_mode.allow_bracket_quotes();
                                    mysql_comment_policy = next_mode
                                        .server_version
                                        .map_or(MysqlCommentPolicy::UnconditionalOnly, MysqlCommentPolicy::server);
                                }
                                MysqlSqlModeTransition::Unknown => {
                                    return SplitScanResult {
                                        statements: out,
                                        unclosed: false,
                                        saw_escaped_quote,
                                        dyn_offset: Some(i),
                                        next_pg_mode: None,
                                        pg_unfinished_tail: None,
                                        tail_undelimited: false,
                                    };
                                }
                                MysqlSqlModeTransition::Unchanged => {}
                            }
                        } else if emitted_stmt
                            && track_inline_sql_mode
                            && engine == DbEngine::Postgres
                            && let Some(last_stmt) = out.last()
                        {
                            let pause_for_uncertain = pg_scs.apply_with_fallback_scs(
                                &last_stmt.sql,
                                !allow_single_quote_backslash,
                            );
                            if let Some(scs) = pg_scs.active {
                                allow_single_quote_backslash = !scs;
                            } else if pause_for_uncertain {
                                return SplitScanResult {
                                    statements: out,
                                    unclosed: false,
                                    saw_escaped_quote,
                                    dyn_offset: Some(i),
                                    next_pg_mode: Some(pg_scs.to_session_mode()),
                                    pg_unfinished_tail: None,
                                    tail_undelimited: false,
                                };
                            }
                        }
                    }
                } else if is_ident_start_for_engine(engine, ch) {
                    escape_cont = EscapeContinuation::None;
                    let word_start = i;
                    i += ch.len_utf8();
                    while i < len {
                        let next_ch = input[i..].chars().next().unwrap_or('\0');
                        if !is_ident_continue_for_engine(engine, next_ch) {
                            break;
                        }
                        i += next_ch.len_utf8();
                    }
                    let word = &input[word_start..i];
                    if stmt_words.len() < 6 {
                        stmt_words.push(word.to_ascii_uppercase());
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_word(word, paren_depth);
                    }
                    if in_compound_body {
                        if at_body_stmt_start && word.eq_ignore_ascii_case("END") {
                            in_compound_body = false;
                        }
                        at_body_stmt_start = false;
                        prev_word_was_begin = false;
                    } else if (engine == DbEngine::Sqlite
                        && paren_depth == 0
                        && word.eq_ignore_ascii_case("BEGIN")
                        && is_sqlite_trigger_header(&stmt_words))
                        || (engine == DbEngine::Postgres
                            && paren_depth == 0
                            && seen_pg_routine_sig
                            && prev_word_was_begin
                            && word.eq_ignore_ascii_case("ATOMIC")
                            && is_pg_routine_header(&stmt_words))
                    {
                        in_compound_body = true;
                        at_body_stmt_start = true;
                        prev_word_was_begin = false;
                    } else {
                        prev_word_was_begin = engine == DbEngine::Postgres
                            && paren_depth == 0
                            && seen_pg_routine_sig
                            && word.eq_ignore_ascii_case("BEGIN");
                    }
                } else if is_sql_whitespace(engine, ch) {
                    if ch == '\n' || ch == '\r' {
                        match escape_cont {
                            EscapeContinuation::AfterClose => {
                                escape_cont = EscapeContinuation::AfterNewline;
                            }
                            EscapeContinuation::PlainAfterClose => {
                                escape_cont = EscapeContinuation::PlainAfterNewline;
                            }
                            _ => {}
                        }
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    i += ch.len_utf8();
                } else if engine == DbEngine::Mysql && ch == ':' && i + 1 < len && bytes[i + 1] == b'=' {
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    mysql_compound.on_literal_or_non_colon_punct(None, paren_depth);
                    i += 2;
                } else {
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    if ch == '(' {
                        if engine == DbEngine::Mysql {
                            mysql_compound.on_literal_or_non_colon_punct(Some('('), paren_depth);
                        }
                        paren_depth += 1;
                    } else if ch == ')' {
                        if engine == DbEngine::Postgres
                            && !in_compound_body
                            && paren_depth == 1
                            && is_pg_routine_header(&stmt_words)
                        {
                            seen_pg_routine_sig = true;
                        }
                        paren_depth = paren_depth.saturating_sub(1);
                        if engine == DbEngine::Mysql {
                            mysql_compound.on_literal_or_non_colon_punct(Some(')'), paren_depth);
                        }
                    } else if engine == DbEngine::Mysql {
                        mysql_compound.on_literal_or_non_colon_punct(Some(ch), paren_depth);
                    }
                    i += ch.len_utf8();
                }
            }
            ScanState::SingleQuote => {
                if bytes[i] == b'\\' {
                    if matches!(engine, DbEngine::Mysql | DbEngine::Postgres)
                        && i + 1 < len
                        && bytes[i + 1] == b'\''
                    {
                        saw_escaped_quote = true;
                    }
                    if allow_single_quote_backslash {
                        i += 1;
                        if i < len {
                            i += char_len_at(input, i);
                        }
                    } else {
                        i += 1;
                    }
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::PlainSingleQuote => {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        escape_cont = EscapeContinuation::PlainAfterClose;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::EscapeSingleQuote => {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(input, i);
                    }
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        escape_cont = EscapeContinuation::AfterClose;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::DoubleQuote => {
                if bytes[i] == b'\\' {
                    if engine == DbEngine::Mysql && i + 1 < len && bytes[i + 1] == b'"' {
                        saw_escaped_quote = true;
                    }
                    if allow_double_quote_backslash {
                        i += 1;
                        if i < len {
                            i += char_len_at(input, i);
                        }
                    } else {
                        i += 1;
                    }
                } else if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::BacktickQuote => {
                if bytes[i] == b'`' {
                    if i + 1 < len && bytes[i + 1] == b'`' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::BracketQuote => {
                if bytes[i] == b']' {
                    if engine == DbEngine::Mysql && i + 1 < len && bytes[i + 1] == b']' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::LineComment => {
                if bytes[i] == b'\n' || (line_comment_ends_on_cr && bytes[i] == b'\r') {
                    match escape_cont {
                        EscapeContinuation::AfterClose => {
                            escape_cont = EscapeContinuation::AfterNewline;
                        }
                        EscapeContinuation::PlainAfterClose => {
                            escape_cont = EscapeContinuation::PlainAfterNewline;
                        }
                        _ => {}
                    }
                    state = ScanState::Normal;
                }
                i += char_len_at(input, i);
            }
            ScanState::BlockComment(depth) => {
                if allow_nested_block_comments && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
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
                    i += char_len_at(input, i);
                }
            }
        }
    }

    let prev_len = out.len();
    if stmt_start < len {
        push_trimmed_statement(input, stmt_start, len, engine, &mut out);
    }
    let tail_emitted = out.len() > prev_len;

    let pg_unfinished_tail = if engine == DbEngine::Postgres {
        let closing_suffix = if let Some(tag) = dollar_tag {
            Some(format!(" {tag}"))
        } else {
            match state {
                ScanState::EscapeSingleQuote => {
                    Some(pg_escape_string_closing_suffix(&input[pg_quote_body_start..]))
                }
                ScanState::SingleQuote => {
                    if allow_single_quote_backslash {
                        Some(pg_escape_string_closing_suffix(&input[pg_quote_body_start..]))
                    } else {
                        Some(" '".to_owned())
                    }
                }
                ScanState::PlainSingleQuote => {
                    if pg_plain_quote_is_unicode {
                        Some(pg_unicode_string_closing_suffix(&input[pg_quote_body_start..]))
                    } else {
                        Some("0'".to_owned())
                    }
                }
                ScanState::DoubleQuote => Some("x\"".to_owned()),
                ScanState::BlockComment(depth) => {
                    Some(format!(" {}", "*/".repeat(depth.max(1))))
                }
                _ => None,
            }
        };
        closing_suffix.map(|closing_suffix| {
            let start_byte = if tail_emitted {
                out.last().map_or(stmt_start, |s| s.start_byte)
            } else {
                trim_span(input, stmt_start, len, engine).0
            };
            PgUnfinishedTail {
                start_byte,
                closing_suffix,
            }
        })
    } else {
        None
    };

    SplitScanResult {
        statements: out,
        unclosed: pg_unfinished_tail.is_some()
            || matches!(
                state,
                ScanState::SingleQuote | ScanState::PlainSingleQuote | ScanState::DoubleQuote
            )
            || (engine == DbEngine::Mysql && state == ScanState::BracketQuote),
        saw_escaped_quote,
        dyn_offset: None,
        next_pg_mode: None,
        pg_unfinished_tail,
        tail_undelimited: tail_emitted,
    }
}

fn scan_plain_top_level_statements(
    input: &str,
    engine: DbEngine,
    mode: MysqlQuoteMode,
    pg_standard_conforming_strings: bool,
) -> (Vec<String>, bool) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut parts = Vec::new();
    let mut stmt_start = 0usize;
    let mut i = 0usize;
    let mut state = ScanState::Normal;
    let mut dollar_tag: Option<String> = None;

    let allow_backtick = matches!(engine, DbEngine::Mysql | DbEngine::Sqlite);
    let allow_bracket =
        engine == DbEngine::Sqlite || (engine == DbEngine::Mysql && mode.allow_bracket_quotes());
    let allow_hash = engine == DbEngine::Mysql;
    let allow_sq_backslash = (engine == DbEngine::Mysql && mode.allow_single_quote_backslash())
        || (engine == DbEngine::Postgres && !pg_standard_conforming_strings);
    let allow_dq_backslash = engine == DbEngine::Mysql && mode.allow_double_quote_backslash();
    let allow_dollar = engine == DbEngine::Postgres;
    let allow_escape = engine == DbEngine::Postgres;
    let allow_nested_block_comments = engine == DbEngine::Postgres;
    let line_comment_ends_on_cr = engine == DbEngine::Postgres;

    let mut stmt_words: Vec<String> = Vec::new();
    let mut in_compound_body = false;
    let mut at_body_stmt_start = false;
    let mut prev_word_was_begin = false;
    let mut paren_depth = 0usize;
    let mut seen_pg_routine_sig = false;
    let mut escape_cont = EscapeContinuation::None;
    let mut mysql_compound = MysqlCompoundTracker::new();

    let mut cur_stmt_has_token = false;
    let mut saw_top_level_semi = false;
    let mut has_exec_after_semi = false;

    while i < len {
        if let Some(ref tag) = dollar_tag {
            if bytes[i] == b'$' && input[i..].starts_with(tag.as_str()) {
                i += tag.len();
                dollar_tag = None;
            } else {
                i += char_len_at(input, i);
            }
            continue;
        }

        match state {
            ScanState::Normal => {
                let ch = input[i..].chars().next().unwrap_or('\0');
                if bytes[i] == b'\'' {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_literal_or_non_colon_punct(None, paren_depth);
                    }
                    state = if allow_escape && escape_cont == EscapeContinuation::AfterNewline {
                        ScanState::EscapeSingleQuote
                    } else if allow_escape && escape_cont == EscapeContinuation::PlainAfterNewline {
                        ScanState::PlainSingleQuote
                    } else {
                        ScanState::SingleQuote
                    };
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if allow_escape
                    && (bytes[i] == b'E' || bytes[i] == b'e')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(engine, input, i)
                {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    state = ScanState::EscapeSingleQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 2;
                } else if allow_escape
                    && (bytes[i] == b'U' || bytes[i] == b'u')
                    && i + 2 < len
                    && bytes[i + 1] == b'&'
                    && bytes[i + 2] == b'\''
                    && !preceded_by_ident(engine, input, i)
                {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    state = ScanState::PlainSingleQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 3;
                } else if allow_escape
                    && matches!(bytes[i], b'X' | b'x' | b'B' | b'b')
                    && i + 1 < len
                    && bytes[i + 1] == b'\''
                    && !preceded_by_ident(engine, input, i)
                {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    state = ScanState::PlainSingleQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 2;
                } else if bytes[i] == b'"' {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    if engine == DbEngine::Mysql {
                        if mode.ansi_quotes {
                            mysql_compound.on_quoted_ident(paren_depth);
                        } else {
                            mysql_compound.on_literal_or_non_colon_punct(None, paren_depth);
                        }
                    }
                    state = ScanState::DoubleQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if allow_backtick && bytes[i] == b'`' {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_quoted_ident(paren_depth);
                    }
                    state = ScanState::BacktickQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if allow_bracket && bytes[i] == b'[' {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_quoted_ident(paren_depth);
                    }
                    state = ScanState::BracketQuote;
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    i += 1;
                } else if is_dash_comment_start(engine, input, i) {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    state = ScanState::LineComment;
                    i += 2;
                } else if allow_hash && bytes[i] == b'#' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    state = ScanState::LineComment;
                    i += 1;
                } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    escape_cont = EscapeContinuation::None;
                    state = ScanState::BlockComment(1);
                    i += 2;
                } else if allow_dollar
                    && bytes[i] == b'$'
                    && !preceded_by_ident(engine, input, i)
                    && let Some(tag) = parse_dollar_tag(&input[i..])
                {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    i += tag.len();
                    dollar_tag = Some(tag.to_owned());
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                } else if bytes[i] == b';' {
                    escape_cont = EscapeContinuation::None;
                    let inside_mysql_compound =
                        engine == DbEngine::Mysql && mysql_compound.is_in_compound();
                    if in_compound_body || inside_mysql_compound {
                        cur_stmt_has_token = true;
                        i += 1;
                        prev_word_was_begin = false;
                        at_body_stmt_start = in_compound_body;
                        if inside_mysql_compound {
                            mysql_compound.on_semicolon();
                        }
                    } else if engine == DbEngine::Postgres && paren_depth > 0 && is_pg_rule_header(&stmt_words) {
                        cur_stmt_has_token = true;
                        i += 1;
                        prev_word_was_begin = false;
                    } else {
                        if cur_stmt_has_token {
                            let (_, _, trimmed) = trim_span(input, stmt_start, i, engine);
                            if !trimmed.is_empty() {
                                parts.push(trimmed.to_owned());
                            }
                        }
                        saw_top_level_semi = true;
                        cur_stmt_has_token = false;
                        i += 1;
                        stmt_start = i;
                        stmt_words.clear();
                        in_compound_body = false;
                        at_body_stmt_start = false;
                        prev_word_was_begin = false;
                        paren_depth = 0;
                        seen_pg_routine_sig = false;
                        if engine == DbEngine::Mysql {
                            mysql_compound.reset();
                        }
                    }
                } else if is_ident_start_for_engine(engine, ch) {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    escape_cont = EscapeContinuation::None;
                    let word_start = i;
                    i += ch.len_utf8();
                    while i < len {
                        let next_ch = input[i..].chars().next().unwrap_or('\0');
                        if !is_ident_continue_for_engine(engine, next_ch) {
                            break;
                        }
                        i += next_ch.len_utf8();
                    }
                    let word = &input[word_start..i];
                    if stmt_words.len() < 6 {
                        stmt_words.push(word.to_ascii_uppercase());
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_word(word, paren_depth);
                    }
                    if in_compound_body {
                        if at_body_stmt_start && word.eq_ignore_ascii_case("END") {
                            in_compound_body = false;
                        }
                        at_body_stmt_start = false;
                        prev_word_was_begin = false;
                    } else if (engine == DbEngine::Sqlite
                        && paren_depth == 0
                        && word.eq_ignore_ascii_case("BEGIN")
                        && is_sqlite_trigger_header(&stmt_words))
                        || (engine == DbEngine::Postgres
                            && paren_depth == 0
                            && seen_pg_routine_sig
                            && prev_word_was_begin
                            && word.eq_ignore_ascii_case("ATOMIC")
                            && is_pg_routine_header(&stmt_words))
                    {
                        in_compound_body = true;
                        at_body_stmt_start = true;
                        prev_word_was_begin = false;
                    } else {
                        prev_word_was_begin = engine == DbEngine::Postgres
                            && paren_depth == 0
                            && seen_pg_routine_sig
                            && word.eq_ignore_ascii_case("BEGIN");
                    }
                } else if is_sql_whitespace(engine, ch) {
                    if ch == '\n' || ch == '\r' {
                        match escape_cont {
                            EscapeContinuation::AfterClose => {
                                escape_cont = EscapeContinuation::AfterNewline;
                            }
                            EscapeContinuation::PlainAfterClose => {
                                escape_cont = EscapeContinuation::PlainAfterNewline;
                            }
                            _ => {}
                        }
                    }
                    if engine == DbEngine::Mysql {
                        mysql_compound.on_whitespace();
                    }
                    i += ch.len_utf8();
                } else if engine == DbEngine::Mysql && ch == ':' && i + 1 < len && bytes[i + 1] == b'=' {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    mysql_compound.on_literal_or_non_colon_punct(None, paren_depth);
                    i += 2;
                } else {
                    cur_stmt_has_token = true;
                    if saw_top_level_semi {
                        has_exec_after_semi = true;
                    }
                    escape_cont = EscapeContinuation::None;
                    prev_word_was_begin = false;
                    at_body_stmt_start = false;
                    if ch == '(' {
                        if engine == DbEngine::Mysql {
                            mysql_compound.on_literal_or_non_colon_punct(Some('('), paren_depth);
                        }
                        paren_depth += 1;
                    } else if ch == ')' {
                        if engine == DbEngine::Postgres
                            && !in_compound_body
                            && paren_depth == 1
                            && is_pg_routine_header(&stmt_words)
                        {
                            seen_pg_routine_sig = true;
                        }
                        paren_depth = paren_depth.saturating_sub(1);
                        if engine == DbEngine::Mysql {
                            mysql_compound.on_literal_or_non_colon_punct(Some(')'), paren_depth);
                        }
                    } else if engine == DbEngine::Mysql {
                        mysql_compound.on_literal_or_non_colon_punct(Some(ch), paren_depth);
                    }
                    i += ch.len_utf8();
                }
            }
            ScanState::SingleQuote => {
                if bytes[i] == b'\\' {
                    if allow_sq_backslash {
                        i += 1;
                        if i < len {
                            i += char_len_at(input, i);
                        }
                    } else {
                        i += 1;
                    }
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::PlainSingleQuote => {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        escape_cont = EscapeContinuation::PlainAfterClose;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::EscapeSingleQuote => {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        i += char_len_at(input, i);
                    }
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        escape_cont = EscapeContinuation::AfterClose;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::DoubleQuote => {
                if bytes[i] == b'\\' {
                    if allow_dq_backslash {
                        i += 1;
                        if i < len {
                            i += char_len_at(input, i);
                        }
                    } else {
                        i += 1;
                    }
                } else if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::BacktickQuote => {
                if bytes[i] == b'`' {
                    if i + 1 < len && bytes[i + 1] == b'`' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::BracketQuote => {
                if bytes[i] == b']' {
                    if engine == DbEngine::Mysql && i + 1 < len && bytes[i + 1] == b']' {
                        i += 2;
                    } else {
                        state = ScanState::Normal;
                        i += 1;
                    }
                } else {
                    i += char_len_at(input, i);
                }
            }
            ScanState::LineComment => {
                if bytes[i] == b'\n' || (line_comment_ends_on_cr && bytes[i] == b'\r') {
                    match escape_cont {
                        EscapeContinuation::AfterClose => {
                            escape_cont = EscapeContinuation::AfterNewline;
                        }
                        EscapeContinuation::PlainAfterClose => {
                            escape_cont = EscapeContinuation::PlainAfterNewline;
                        }
                        _ => {}
                    }
                    state = ScanState::Normal;
                }
                i += char_len_at(input, i);
            }
            ScanState::BlockComment(depth) => {
                if allow_nested_block_comments && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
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
                    i += char_len_at(input, i);
                }
            }
        }
    }

    if cur_stmt_has_token && stmt_start < len {
        let (_, _, trimmed) = trim_span(input, stmt_start, len, engine);
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }

    (parts, has_exec_after_semi)
}

pub(crate) fn split_unwrapped_top_level_statements(
    engine: DbEngine,
    sql: &str,
    mode: MysqlQuoteMode,
) -> Vec<String> {
    scan_plain_top_level_statements(sql, engine, mode, true).0
}

pub(crate) fn unwrapped_sql_has_multiple_statements(
    engine: DbEngine,
    sql: &str,
    mode: MysqlQuoteMode,
) -> bool {
    scan_plain_top_level_statements(sql, engine, mode, true).1
}

/// Returns `true` if a single PostgreSQL statement slice contains multiple top-level
/// semicolon-separated statements under `standard_conforming_strings`.
pub fn postgres_slice_has_multiple_statements(
    sql: &str,
    standard_conforming_strings: bool,
) -> bool {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    scan_plain_top_level_statements(
        sql,
        DbEngine::Postgres,
        MysqlQuoteMode::DEFAULT,
        standard_conforming_strings,
    )
    .1
}

/// Returns `true` if a single MySQL statement slice may unwrap into multiple server statements
/// separated by a top-level semicolon.
pub fn mysql_slice_has_multiple_statements(sql: &str, mysql_mode: Option<MysqlQuoteMode>) -> bool {
    mysql_slice_has_multiple_statements_with_server_version(sql, mysql_mode, None)
}

fn mysql_slice_has_multiple_statements_with_server_version(
    sql: &str,
    mysql_mode: Option<MysqlQuoteMode>,
    fallback_server_version: Option<MysqlServerVersion>,
) -> bool {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let check_mode = |mode: MysqlQuoteMode| {
        if let Some(sv) = mode.server_version {
            return mysql_policies_for_known_server(sql, sv)
                .into_iter()
                .any(|policy| {
                    let effective_mode = policy.apply_to_mode(mode);
                    let (unwrapped, _, _) =
                        unwrap_mysql_executable_comments_with_policy(sql, effective_mode, policy);
                    unwrapped_sql_has_multiple_statements(
                        DbEngine::Mysql,
                        &unwrapped,
                        effective_mode,
                    )
                });
        }
        let plausible = plausible_mysql_comment_policies(sql, mode, None);
        if plausible.budget_exhausted {
            return true;
        }
        plausible.policies.into_iter().any(|policy| {
            let effective_mode = policy.apply_to_mode(mode);
            let (unwrapped, _, _) =
                unwrap_mysql_executable_comments_with_policy(sql, effective_mode, policy);
            unwrapped_sql_has_multiple_statements(DbEngine::Mysql, &unwrapped, effective_mode)
        })
    };

    if let Some(mode) = mysql_mode {
        return check_mode(mode);
    }

    let mut modes = vec![
        MysqlQuoteMode::DEFAULT.with_server_version(fallback_server_version),
        MysqlQuoteMode::ANSI_QUOTES.with_server_version(fallback_server_version),
        MysqlQuoteMode::NO_BACKSLASH_ESCAPES.with_server_version(fallback_server_version),
        MysqlQuoteMode::ANSI_AND_NO_BACKSLASH.with_server_version(fallback_server_version),
    ];
    if sql.contains('[')
        && !matches!(
            fallback_server_version,
            Some(sv) if sv.flavor == MysqlFlavor::Mysql
        )
    {
        modes.push(MysqlQuoteMode::MSSQL.with_server_version(fallback_server_version));
        modes.push(MysqlQuoteMode::MSSQL_AND_NO_BACKSLASH.with_server_version(fallback_server_version));
    }
    modes.into_iter().any(check_mode)
}

/// Validates that each non-empty statement in a MySQL execution batch resolves to at most one
/// server statement under the live quote mode and inline `SET SESSION sql_mode` transitions.
pub fn validate_mysql_single_statement_batch(
    statements: &[String],
    initial_mode: Option<MysqlQuoteMode>,
) -> Result<(), String> {
    let known_server_version = initial_mode.and_then(|m| m.server_version);
    let mut active_mode = initial_mode;
    for raw_stmt in statements {
        let stmt = trim_sql_whitespace_for_engine(DbEngine::Mysql, raw_stmt);
        if stmt.is_empty() {
            continue;
        }
        if mysql_slice_has_multiple_statements_with_server_version(
            stmt,
            active_mode,
            known_server_version,
        ) {
            return Err(
                "MySQL statement expands to multiple semicolon-separated statements; split statements before executing"
                    .to_owned(),
            );
        }
        if let Some(cur) = active_mode {
            match parse_inline_mysql_set_sql_mode(
                stmt,
                cur,
                ConditionalCommentModePolicy::FailClosed,
            ) {
                MysqlSqlModeTransition::Known(next) => active_mode = Some(next),
                MysqlSqlModeTransition::Unknown => active_mode = None,
                MysqlSqlModeTransition::Unchanged => {}
            }
        }
    }
    Ok(())
}

/// Returns the active selection if non-empty, or the PostgreSQL statement containing the caret.
pub fn statement_at_cursor(input: &str, anchor: usize, focus: usize) -> Option<SqlStatement> {
    statement_at_cursor_for_engine(input, anchor, focus, DbEngine::Postgres)
}

/// Returns the active selection if non-empty, or the dialect-aware statement containing the caret.
pub fn statement_at_cursor_for_engine(
    input: &str,
    anchor: usize,
    focus: usize,
    engine: DbEngine,
) -> Option<SqlStatement> {
    statement_at_cursor_for_engine_with_mysql_mode(input, anchor, focus, engine, None)
}

/// Returns the active selection if non-empty, or the statement containing the caret using an
/// optional live MySQL [`MysqlQuoteMode`].
pub fn statement_at_cursor_for_engine_with_mysql_mode(
    input: &str,
    anchor: usize,
    focus: usize,
    engine: DbEngine,
    mysql_mode: Option<MysqlQuoteMode>,
) -> Option<SqlStatement> {
    statement_at_cursor_for_engine_with_session_mode(
        input,
        anchor,
        focus,
        engine,
        SqlSessionMode::mysql(mysql_mode),
    )
}

/// Returns the active selection if non-empty, or the statement containing the caret using live
/// [`SqlSessionMode`] flags.
pub fn statement_at_cursor_for_engine_with_session_mode(
    input: &str,
    anchor: usize,
    focus: usize,
    engine: DbEngine,
    session_mode: SqlSessionMode,
) -> Option<SqlStatement> {
    let a = clamp_char_boundary(input, anchor);
    let b = clamp_char_boundary(input, focus);
    if a != b {
        let lo = a.min(b);
        let hi = a.max(b);
        let (start_byte, end_byte, trimmed) = trim_span(input, lo, hi, engine);
        if has_executable_sql_for_engine(trimmed, engine) {
            return Some(SqlStatement {
                sql: trimmed.to_owned(),
                start_byte,
                end_byte,
            });
        }
        return None;
    }

    let stmts = split_statements_for_engine_with_session_opts(input, engine, session_mode, false);
    if stmts.is_empty() {
        return None;
    }

    for stmt in &stmts {
        let end_with_semi = input[stmt.end_byte..]
            .chars()
            .next()
            .filter(|&c| c == ';')
            .map_or(stmt.end_byte, |c| stmt.end_byte + c.len_utf8());
        if b >= stmt.start_byte && b <= end_with_semi {
            return Some(stmt.clone());
        }
    }

    let last_nl = input[..b].rfind('\n');
    if let Some(stmt) = stmts.iter().rfind(|stmt| stmt.end_byte < b)
        && last_nl.is_none_or(|nl| stmt.end_byte > nl)
    {
        return Some(stmt.clone());
    }

    if let Some(after) = stmts.iter().find(|s| s.start_byte > b) {
        return Some(after.clone());
    }
    stmts.last().cloned()
}

/// Computes 1-based `(line, column)` from a UTF-8 byte offset inside `input`.
pub fn cursor_line_col(input: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = clamp_char_boundary(input, byte_offset);
    let prefix = &input[..clamped];
    let line = 1 + prefix.bytes().filter(|&b| b == b'\n').count();
    let last_line = prefix.rsplit('\n').next().unwrap_or(prefix);
    let col = 1 + last_line.chars().count();
    (line, col)
}

