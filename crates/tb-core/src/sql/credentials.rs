use super::*;

use super::mysql_mode::*;
use super::pg_mode::*;
use super::split::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CredTok {
    Word(String),
    Literal(String),
    TypedLiteral(String),
    HexLiteral(String),
    DoubleQuoted(String),
    QuotedIdent(String),
    Number(String),
    Other,
    Punct(char),
}

fn is_cred_value_tok(engine: DbEngine, tok: &CredTok, allow_placeholder: bool) -> bool {
    matches!(tok, CredTok::Literal(_) | CredTok::TypedLiteral(_) | CredTok::HexLiteral(_))
        || (engine == DbEngine::Mysql && matches!(tok, CredTok::DoubleQuoted(_)))
        || (allow_placeholder && matches!(tok, CredTok::Punct('?')))
}

fn skip_pg_ws_and_comments_with_newline(sql: &str, mut i: usize) -> (usize, bool) {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut saw_newline = false;
    while i < len {
        let ch = sql[i..].chars().next().unwrap_or('\0');
        if is_sql_whitespace(DbEngine::Postgres, ch) {
            if ch == '\n' || ch == '\r' {
                saw_newline = true;
            }
            i += ch.len_utf8();
        } else if is_dash_comment_start(DbEngine::Postgres, sql, i) {
            i += 2;
            while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += char_len_at(sql, i);
            }
            if i < len && (bytes[i] == b'\n' || bytes[i] == b'\r') {
                saw_newline = true;
                i += 1;
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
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
            break;
        }
    }
    (i, saw_newline)
}

fn push_unicode_scalar(out: &mut Vec<u8>, ch: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

fn read_pg_escape_string_part(input: &str, mut i: usize) -> (usize, Vec<u8>, bool, bool) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut closed = false;
    let mut used_raw_byte_escape = false;
    i += 1;
    while i < len {
        if bytes[i] == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\'' {
                out.push(b'\'');
                i += 2;
            } else {
                i += 1;
                closed = true;
                break;
            }
        } else if bytes[i] == b'\\' {
            i += 1;
            if i >= len {
                break;
            }
            match bytes[i] {
                b'b' => {
                    out.push(b'\x08');
                    i += 1;
                }
                b'f' => {
                    out.push(b'\x0c');
                    i += 1;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'\\' | b'\'' => {
                    out.push(bytes[i]);
                    i += 1;
                }
                b'x' => {
                    let count = input[i + 1..]
                        .bytes()
                        .take(2)
                        .take_while(u8::is_ascii_hexdigit)
                        .count();
                    if count > 0
                        && let Ok(byte) = u8::from_str_radix(&input[i + 1..i + 1 + count], 16)
                    {
                        if byte == 0 {
                            return (i + 1 + count, Vec::new(), false, true);
                        }
                        used_raw_byte_escape = true;
                        out.push(byte);
                        i += 1 + count;
                    } else {
                        out.push(b'x');
                        i += 1;
                    }
                }
                b'u' => {
                    if input
                        .get(i + 1..i + 5)
                        .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        && let Ok(cp) = u32::from_str_radix(&input[i + 1..i + 5], 16)
                    {
                        if cp == 0 {
                            return (i + 5, Vec::new(), false, used_raw_byte_escape);
                        }
                        if (0xD800..=0xDBFF).contains(&cp)
                            && input.get(i + 5..i + 7) == Some("\\u")
                            && input
                                .get(i + 7..i + 11)
                                .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                            && let Ok(low) = u32::from_str_radix(&input[i + 7..i + 11], 16)
                            && (0xDC00..=0xDFFF).contains(&low)
                            && let Some(ch) =
                                char::from_u32(0x10000 + (((cp - 0xD800) << 10) | (low - 0xDC00)))
                        {
                            push_unicode_scalar(&mut out, ch);
                            i += 11;
                            continue;
                        }
                        let Some(ch) = char::from_u32(cp) else {
                            return (i + 5, Vec::new(), false, used_raw_byte_escape);
                        };
                        push_unicode_scalar(&mut out, ch);
                        i += 5;
                    } else {
                        out.push(b'u');
                        i += 1;
                    }
                }
                b'U' => {
                    if input
                        .get(i + 1..i + 9)
                        .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        && let Ok(cp) = u32::from_str_radix(&input[i + 1..i + 9], 16)
                    {
                        if cp == 0 {
                            return (i + 9, Vec::new(), false, used_raw_byte_escape);
                        }
                        let Some(ch) = char::from_u32(cp) else {
                            return (i + 9, Vec::new(), false, used_raw_byte_escape);
                        };
                        push_unicode_scalar(&mut out, ch);
                        i += 9;
                    } else {
                        out.push(b'U');
                        i += 1;
                    }
                }
                b'0'..=b'7' => {
                    let count = input[i..]
                        .bytes()
                        .take(3)
                        .take_while(|b| (b'0'..=b'7').contains(b))
                        .count();
                    let val = u32::from_str_radix(&input[i..i + count], 8).unwrap_or(0);
                    // PG scan.l truncates 3-digit octal escapes to unsigned char (`\441` -> 0x21).
                    let byte = (val & 0xFF) as u8;
                    if byte == 0 {
                        return (i + count, Vec::new(), false, true);
                    }
                    used_raw_byte_escape = true;
                    out.push(byte);
                    i += count;
                }
                _ => {
                    let ch = input[i..].chars().next().unwrap_or('\0');
                    push_unicode_scalar(&mut out, ch);
                    i += ch.len_utf8();
                }
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or('\0');
            push_unicode_scalar(&mut out, ch);
            i += ch.len_utf8();
        }
    }
    (i, out, closed, used_raw_byte_escape)
}

fn is_valid_pg_uescape_char(ch: char) -> bool {
    !ch.is_ascii_hexdigit()
        && !matches!(ch, '+' | '\'' | '"')
        && !is_sql_whitespace(DbEngine::Postgres, ch)
}

fn single_valid_uescape_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return None;
    };
    is_valid_pg_uescape_char(ch).then_some(ch)
}

fn read_pg_uescape_char(sql: &str, i: usize) -> Option<(usize, char)> {
    let bytes = sql.as_bytes();
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'\'' {
        let (mut next_i, mut out, closed) = read_quoted_raw(sql, i, b'\'', false);
        if !closed {
            return None;
        }
        loop {
            let (j, saw_nl) = skip_pg_ws_and_comments_with_newline(sql, next_i);
            if saw_nl && j < bytes.len() && bytes[j] == b'\'' {
                let (k, part, part_closed) = read_quoted_raw(sql, j, b'\'', false);
                if !part_closed {
                    return None;
                }
                out.push_str(&part);
                next_i = k;
            } else {
                break;
            }
        }
        return single_valid_uescape_char(&out).map(|ch| (next_i, ch));
    }
    if (bytes[i] == b'E' || bytes[i] == b'e') && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
        let (mut next_i, mut out, closed, mut used_raw_byte_escape) =
            read_pg_escape_string_part(sql, i + 1);
        if !closed {
            return None;
        }
        loop {
            let (j, saw_nl) = skip_pg_ws_and_comments_with_newline(sql, next_i);
            if saw_nl && j < bytes.len() && bytes[j] == b'\'' {
                let (k, part, part_closed, part_raw) = read_pg_escape_string_part(sql, j);
                if !part_closed {
                    return None;
                }
                used_raw_byte_escape |= part_raw;
                out.extend_from_slice(&part);
                next_i = k;
            } else {
                break;
            }
        }
        if out.len() == 1 {
            let ch = char::from(out[0]);
            return is_valid_pg_uescape_char(ch).then_some((next_i, ch));
        }
        if !used_raw_byte_escape {
            let decoded = String::from_utf8(out).ok()?;
            return single_valid_uescape_char(&decoded).map(|ch| (next_i, ch));
        }
        return None;
    }
    if bytes[i] == b'$'
        && let Some(tag) = parse_dollar_tag(&sql[i..])
    {
        let body_start = i + tag.len();
        let end_rel = sql[body_start..].find(tag)?;
        let body = &sql[body_start..body_start + end_rel];
        return single_valid_uescape_char(body).map(|ch| (body_start + end_rel + tag.len(), ch));
    }
    None
}

fn decode_pg_unicode_escapes(raw: &str, esc: char) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let ch = raw[i..].chars().next().unwrap_or('\0');
        let next = i + ch.len_utf8();
        if ch == esc {
            let rest = &raw[next..];
            if rest.starts_with(esc) {
                out.push(esc);
                i = next + esc.len_utf8();
                continue;
            }
            if rest.starts_with('+')
                && rest.get(1..7).is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                && let Some(decoded) = u32::from_str_radix(&rest[1..7], 16).ok().and_then(char::from_u32)
            {
                out.push(decoded);
                i = next + 7;
                continue;
            }
            if rest.get(..4).is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                && let Some(decoded) = u32::from_str_radix(&rest[..4], 16).ok().and_then(char::from_u32)
            {
                out.push(decoded);
                i = next + 4;
                continue;
            }
        }
        out.push(ch);
        i = next;
    }
    out
}

fn read_optional_pg_uescape(sql: &str, after_lit: usize) -> (usize, char) {
    let (j, _) = skip_pg_ws_and_comments_with_newline(sql, after_lit);
    if sql.get(j..j + 7).is_some_and(|kw| kw.eq_ignore_ascii_case("UESCAPE"))
        && sql[j + 7..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_continue_for_engine(DbEngine::Postgres, c))
    {
        let (k, _) = skip_pg_ws_and_comments_with_newline(sql, j + 7);
        if let Some((after_esc, parsed_esc)) = read_pg_uescape_char(sql, k) {
            return (after_esc, parsed_esc);
        }
    }
    (after_lit, '\\')
}

fn read_pg_unicode_string(sql: &str, quote_pos: usize) -> (usize, String) {
    let bytes = sql.as_bytes();
    let (mut after_lit, mut raw, closed) = read_quoted_raw(sql, quote_pos, b'\'', false);
    if closed {
        loop {
            let (j, saw_nl) = skip_pg_ws_and_comments_with_newline(sql, after_lit);
            if saw_nl && j < bytes.len() && bytes[j] == b'\'' {
                let (k, part, part_closed) = read_quoted_raw(sql, j, b'\'', false);
                raw.push_str(&part);
                after_lit = k;
                if !part_closed {
                    break;
                }
            } else {
                break;
            }
        }
    }
    let (next_i, esc) = if closed {
        read_optional_pg_uescape(sql, after_lit)
    } else {
        (after_lit, '\\')
    };
    (next_i, decode_pg_unicode_escapes(&raw, esc))
}

fn read_pg_unicode_ident(sql: &str, quote_pos: usize) -> (usize, String) {
    let (after_quote, raw, closed) = read_quoted_raw(sql, quote_pos, b'"', false);
    let (next_i, esc) = if closed {
        read_optional_pg_uescape(sql, after_quote)
    } else {
        (after_quote, '\\')
    };
    (next_i, decode_pg_unicode_escapes(&raw, esc))
}

pub(super) fn tokenize_statement_for_credentials_with_mode(
    engine: DbEngine,
    sql: &str,
    mysql_mode: MysqlQuoteMode,
    comment_policy: MysqlCommentPolicy,
    pg_standard_conforming_strings: bool,
) -> Vec<CredTok> {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let mut escape_cont = EscapeContinuation::None;
    let mut mysql_exec_depth = 0usize;

    let effective_mysql_mode = comment_policy.apply_to_mode(mysql_mode);
    let allow_backtick = matches!(engine, DbEngine::Mysql | DbEngine::Sqlite);
    let allow_bracket = engine == DbEngine::Sqlite
        || (engine == DbEngine::Mysql && effective_mysql_mode.allow_bracket_quotes());
    let allow_hash = engine == DbEngine::Mysql;
    let allow_sq_backslash =
        engine == DbEngine::Mysql && effective_mysql_mode.allow_single_quote_backslash();
    let allow_dq_backslash =
        engine == DbEngine::Mysql && effective_mysql_mode.allow_double_quote_backslash();
    let allow_dollar = engine == DbEngine::Postgres;
    let allow_escape = engine == DbEngine::Postgres;
    let pg_legacy_escape = engine == DbEngine::Postgres && !pg_standard_conforming_strings;
    let allow_nested = engine == DbEngine::Postgres;
    let line_comment_ends_on_cr = engine == DbEngine::Postgres;

    while i < len {
        let ch = sql[i..].chars().next().unwrap_or('\0');
        if is_sql_whitespace(engine, ch) {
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
            i += ch.len_utf8();
        } else if is_dash_comment_start(engine, sql, i) {
            i += 2;
            while i < len && bytes[i] != b'\n' && (!line_comment_ends_on_cr || bytes[i] != b'\r') {
                i += char_len_at(sql, i);
            }
            if i < len && (bytes[i] == b'\n' || (line_comment_ends_on_cr && bytes[i] == b'\r')) {
                match escape_cont {
                    EscapeContinuation::AfterClose => {
                        escape_cont = EscapeContinuation::AfterNewline;
                    }
                    EscapeContinuation::PlainAfterClose => {
                        escape_cont = EscapeContinuation::PlainAfterNewline;
                    }
                    _ => {}
                }
                i += 1;
            }
        } else if allow_hash && bytes[i] == b'#' {
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(sql, i);
            }
            if i < len && bytes[i] == b'\n' {
                i += 1;
            }
        } else if mysql_exec_depth > 0 && i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
            escape_cont = EscapeContinuation::None;
            mysql_exec_depth -= 1;
            i += 2;
        } else if engine == DbEngine::Mysql
            && let Some(header) = parse_mysql_exec_comment_header(&sql[i..], comment_policy.lexer())
        {
            escape_cont = EscapeContinuation::None;
            if comment_policy.should_unwrap(header) {
                i += comment_policy.unwrap_prefix_len(header);
                mysql_exec_depth += 1;
            } else {
                i = skip_mysql_block_comment_body(
                    sql,
                    i + header.prefix_len,
                    comment_policy.inactive_comment_allows_nested(header),
                );
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            escape_cont = EscapeContinuation::None;
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if allow_nested && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += char_len_at(sql, i);
                }
            }
        } else if bytes[i] == b'\'' {
            let force_plain = allow_escape && escape_cont == EscapeContinuation::PlainAfterNewline;
            let use_escape = !force_plain
                && ((allow_escape && escape_cont == EscapeContinuation::AfterNewline)
                    || pg_legacy_escape);
            if force_plain {
                let (next_i, text, closed) = read_quoted_raw(sql, i, b'\'', false);
                i = next_i;
                escape_cont = if closed {
                    EscapeContinuation::PlainAfterClose
                } else {
                    EscapeContinuation::None
                };
                toks.push(CredTok::Literal(text));
            } else if use_escape {
                let (part_end, bytes_out, closed, _) = read_pg_escape_string_part(sql, i);
                i = if closed {
                    part_end
                } else {
                    skip_quoted_bytes(sql, i, b'\'', true)
                };
                escape_cont = if closed {
                    EscapeContinuation::AfterClose
                } else {
                    EscapeContinuation::None
                };
                toks.push(CredTok::Literal(
                    String::from_utf8_lossy(&bytes_out).into_owned(),
                ));
            } else {
                let (next_i, text, _) = read_quoted_raw(sql, i, b'\'', allow_sq_backslash);
                i = next_i;
                escape_cont = EscapeContinuation::None;
                toks.push(CredTok::Literal(text));
            }
        } else if allow_escape
            && (bytes[i] == b'E' || bytes[i] == b'e')
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && !preceded_by_ident(engine, sql, i)
        {
            let (part_end, bytes_out, closed, _) = read_pg_escape_string_part(sql, i + 1);
            i = if closed {
                part_end
            } else {
                skip_quoted_bytes(sql, i + 1, b'\'', true)
            };
            escape_cont = if closed {
                EscapeContinuation::AfterClose
            } else {
                EscapeContinuation::None
            };
            toks.push(CredTok::Literal(
                String::from_utf8_lossy(&bytes_out).into_owned(),
            ));
        } else if allow_escape
            && (bytes[i] == b'U' || bytes[i] == b'u')
            && i + 2 < len
            && bytes[i + 1] == b'&'
            && bytes[i + 2] == b'\''
            && !preceded_by_ident(engine, sql, i)
        {
            escape_cont = EscapeContinuation::PlainAfterClose;
            let (next_i, text) = read_pg_unicode_string(sql, i + 2);
            i = next_i;
            toks.push(CredTok::Literal(text));
        } else if allow_escape
            && (bytes[i] == b'U' || bytes[i] == b'u')
            && i + 2 < len
            && bytes[i + 1] == b'&'
            && bytes[i + 2] == b'"'
            && !preceded_by_ident(engine, sql, i)
        {
            escape_cont = EscapeContinuation::None;
            let (next_i, ident) = read_pg_unicode_ident(sql, i + 2);
            i = next_i;
            toks.push(CredTok::DoubleQuoted(ident));
        } else if matches!(engine, DbEngine::Postgres | DbEngine::Mysql)
            && (bytes[i] == b'N' || bytes[i] == b'n')
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && !preceded_by_ident(engine, sql, i)
        {
            if pg_legacy_escape {
                let (part_end, bytes_out, closed, _) = read_pg_escape_string_part(sql, i + 1);
                i = if closed {
                    part_end
                } else {
                    skip_quoted_bytes(sql, i + 1, b'\'', true)
                };
                escape_cont = if closed {
                    EscapeContinuation::AfterClose
                } else {
                    EscapeContinuation::None
                };
                let text = String::from_utf8_lossy(&bytes_out).into_owned();
                toks.push(if engine == DbEngine::Postgres {
                    CredTok::TypedLiteral(text)
                } else {
                    CredTok::Literal(text)
                });
            } else {
                escape_cont = EscapeContinuation::None;
                let (next_i, text, _) = read_quoted_raw(sql, i + 1, b'\'', allow_sq_backslash);
                i = next_i;
                toks.push(if engine == DbEngine::Postgres {
                    CredTok::TypedLiteral(text)
                } else {
                    CredTok::Literal(text)
                });
            }
        } else if allow_escape
            && (bytes[i] == b'B' || bytes[i] == b'b')
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && !preceded_by_ident(engine, sql, i)
        {
            let (next_i, text, closed) = read_quoted_raw(sql, i + 1, b'\'', false);
            i = next_i;
            escape_cont = if closed {
                EscapeContinuation::PlainAfterClose
            } else {
                EscapeContinuation::None
            };
            toks.push(CredTok::TypedLiteral(text));
        } else if matches!(engine, DbEngine::Postgres | DbEngine::Mysql | DbEngine::Sqlite)
            && (bytes[i] == b'X' || bytes[i] == b'x')
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && !preceded_by_ident(engine, sql, i)
        {
            escape_cont = EscapeContinuation::None;
            let (next_i, text, _) = read_quoted_raw(sql, i + 1, b'\'', false);
            i = next_i;
            toks.push(CredTok::HexLiteral(text.to_ascii_uppercase()));
        } else if engine == DbEngine::Mysql
            && bytes[i] == b'0'
            && i + 2 < len
            && bytes[i + 1] == b'x'
            && bytes[i + 2].is_ascii_hexdigit()
            && !preceded_by_ident(engine, sql, i)
        {
            escape_cont = EscapeContinuation::None;
            let hex_start = i + 2;
            let mut hex_end = hex_start;
            while hex_end < len && bytes[hex_end].is_ascii_hexdigit() {
                hex_end += 1;
            }
            i = hex_end;
            toks.push(CredTok::HexLiteral(sql[hex_start..hex_end].to_ascii_uppercase()));
        } else if bytes[i] == b'"' {
            escape_cont = EscapeContinuation::None;
            let (next_i, ident, _) = read_quoted_raw(sql, i, b'"', allow_dq_backslash);
            i = next_i;
            toks.push(CredTok::DoubleQuoted(ident));
        } else if allow_backtick && bytes[i] == b'`' {
            escape_cont = EscapeContinuation::None;
            let (next_i, ident, _) = read_quoted_raw(sql, i, b'`', false);
            i = next_i;
            toks.push(CredTok::QuotedIdent(ident.to_ascii_uppercase()));
        } else if allow_bracket && bytes[i] == b'[' {
            escape_cont = EscapeContinuation::None;
            let (next_i, ident, _) = read_bracket_raw(sql, i, engine == DbEngine::Mysql);
            i = next_i;
            toks.push(CredTok::QuotedIdent(ident.to_ascii_uppercase()));
        } else if allow_dollar
            && bytes[i] == b'$'
            && !preceded_by_ident(engine, sql, i)
            && let Some(tag) = parse_dollar_tag(&sql[i..])
        {
            escape_cont = EscapeContinuation::None;
            let body_start = i + tag.len();
            let mut body_end = len;
            i = body_start;
            while i < len {
                if bytes[i] == b'$' && sql[i..].starts_with(tag) {
                    body_end = i;
                    i += tag.len();
                    break;
                }
                i += char_len_at(sql, i);
            }
            toks.push(CredTok::Literal(sql[body_start..body_end].to_owned()));
        } else if is_ident_start_for_engine(engine, ch) {
            escape_cont = EscapeContinuation::None;
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let next_ch = sql[i..].chars().next().unwrap_or('\0');
                if !is_ident_continue_for_engine(engine, next_ch) {
                    break;
                }
                i += next_ch.len_utf8();
            }
            toks.push(CredTok::Word(sql[start..i].to_ascii_uppercase()));
        } else if ch.is_ascii_digit() {
            escape_cont = EscapeContinuation::None;
            let start = i;
            i += 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            toks.push(CredTok::Number(sql[start..i].to_owned()));
        } else if matches!(ch, '=' | '(' | ')' | '[' | ']' | ';' | ',' | '.' | '?' | '@' | ':' | '>' | '|') {
            escape_cont = EscapeContinuation::None;
            i += ch.len_utf8();
            toks.push(CredTok::Punct(ch));
        } else {
            escape_cont = EscapeContinuation::None;
            i += ch.len_utf8();
            toks.push(CredTok::Other);
        }
    }
    toks
}

fn is_cred_value_or_password_fn(
    engine: DbEngine,
    toks: &[CredTok],
    pos: usize,
    allow_placeholder: bool,
) -> bool {
    if toks
        .get(pos)
        .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
    {
        return true;
    }
    if matches!(toks.get(pos), Some(CredTok::Word(w)) if w == "PASSWORD" || w == "OLD_PASSWORD") {
        if toks
            .get(pos + 1)
            .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
        {
            return true;
        }
        if matches!(toks.get(pos + 1), Some(CredTok::Punct('(')))
            && toks
                .get(pos + 2)
                .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
        {
            return true;
        }
    }
    false
}

fn is_sqlite_key_pragma_name(tok: &CredTok) -> bool {
    let (CredTok::Word(k) | CredTok::DoubleQuoted(k) | CredTok::QuotedIdent(k) | CredTok::Literal(k)) = tok else {
        return false;
    };
    matches!(
        k.to_ascii_uppercase().as_str(),
        "KEY" | "REKEY" | "HEXKEY" | "HEXREKEY" | "TEXTKEY" | "TEXTREKEY"
    )
}

fn contains_identified_secret(engine: DbEngine, toks: &[CredTok], allow_placeholder: bool) -> bool {
    let mut in_identified_with = false;
    for idx in 0..toks.len() {
        let CredTok::Word(w) = &toks[idx] else {
            continue;
        };
        if in_identified_with
            && (w == "BY" || w == "AS" || w == "USING")
            && is_cred_value_or_password_fn(engine, toks, idx + 1, allow_placeholder)
        {
            return true;
        }
        if w != "IDENTIFIED" {
            continue;
        }
        if matches!(
            toks.get(idx + 1),
            Some(CredTok::Word(op)) if op == "BY" || op == "AS" || op == "USING"
        ) && is_cred_value_or_password_fn(engine, toks, idx + 2, allow_placeholder)
        {
            return true;
        }
        if matches!(
            toks.get(idx + 1),
            Some(CredTok::Word(op)) if op == "WITH" || op == "VIA"
        ) {
            in_identified_with = true;
        }
    }
    false
}

fn contains_password_literal(engine: DbEngine, toks: &[CredTok], allow_placeholder: bool) -> bool {
    for idx in 0..toks.len() {
        let (CredTok::Word(w) | CredTok::DoubleQuoted(w)) = &toks[idx] else {
            continue;
        };
        if !w.eq_ignore_ascii_case("PASSWORD") {
            continue;
        }
        if toks
            .get(idx + 1)
            .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
        {
            return true;
        }
        if matches!(toks.get(idx + 1), Some(CredTok::Punct('=')))
            && toks
                .get(idx + 2)
                .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
        {
            return true;
        }
    }
    false
}

fn decode_percent_ascii_upper(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(val) = u8::from_str_radix(&raw[i + 1..i + 3], 16)
        {
            out.push(char::from(val).to_ascii_uppercase());
            i += 3;
            continue;
        }
        out.push(char::from(bytes[i]).to_ascii_uppercase());
        i += 1;
    }
    out
}

fn sqlite_uri_has_key_param(uri: &str) -> bool {
    let before_frag = uri.split('#').next().unwrap_or(uri);
    let Some((_, query)) = before_frag.split_once('?') else {
        return false;
    };
    query.split('&').any(|param| {
        let key = param.split('=').next().unwrap_or("");
        let decoded = decode_percent_ascii_upper(key);
        matches!(
            decoded.as_str(),
            "KEY" | "HEXKEY" | "TEXTKEY" | "REKEY" | "HEXREKEY" | "TEXTREKEY"
        )
    })
}

fn sqlite_attach_sets_credentials(toks: &[CredTok]) -> bool {
    if !matches!(toks.first(), Some(CredTok::Word(w)) if w == "ATTACH") {
        return false;
    }
    let mut paren_depth = 0usize;
    let as_idx = (1..toks.len()).find(|&idx| match &toks[idx] {
        CredTok::Punct('(') => {
            paren_depth += 1;
            false
        }
        CredTok::Punct(')') => {
            paren_depth = paren_depth.saturating_sub(1);
            false
        }
        CredTok::Word(w) if paren_depth == 0 && w == "AS" => true,
        _ => false,
    });

    let target_toks = as_idx.map_or(&toks[1..], |idx| &toks[1..idx]);
    let mut joined_uri = String::new();
    for tok in target_toks {
        if let CredTok::Literal(s) | CredTok::DoubleQuoted(s) = tok {
            joined_uri.push_str(s);
        }
    }
    if sqlite_uri_has_key_param(&joined_uri) {
        return true;
    }

    if let Some(idx) = as_idx {
        let mut schema_paren_depth = 0usize;
        for (k, tok) in toks.iter().enumerate().skip(idx + 1) {
            match tok {
                CredTok::Punct('(') => schema_paren_depth += 1,
                CredTok::Punct(')') => schema_paren_depth = schema_paren_depth.saturating_sub(1),
                CredTok::Word(w)
                    if k >= idx + 2
                        && schema_paren_depth == 0
                        && w == "KEY"
                        && k + 1 < toks.len() =>
                {
                    return true;
                }
                _ => {}
            }
        }
        return false;
    }

    (2..toks.len().saturating_sub(1))
        .any(|idx| matches!(&toks[idx], CredTok::Word(w) if w == "KEY"))
}

fn strip_mariadb_set_statement_tokens(mut toks: &[CredTok]) -> &[CredTok] {
    while matches!(
        toks,
        [CredTok::Word(a), CredTok::Word(b), ..] if a == "SET" && b == "STATEMENT"
    ) {
        let mut depth = 0usize;
        let Some(for_idx) = toks[2..].iter().position(|tok| match tok {
            CredTok::Punct('(') => {
                depth += 1;
                false
            }
            CredTok::Punct(')') => {
                depth = depth.saturating_sub(1);
                false
            }
            CredTok::Word(w) if depth == 0 && w == "FOR" => true,
            _ => false,
        }) else {
            return toks;
        };
        toks = &toks[2 + for_idx + 1..];
    }
    toks
}

fn find_cred_top_level_kw(toks: &[CredTok], target_kw: &str) -> Option<usize> {
    let mut paren_depth = 0usize;
    let mut expr_case_depth = 0usize;
    for (idx, tok) in toks.iter().enumerate() {
        match tok {
            CredTok::Punct('(') => paren_depth += 1,
            CredTok::Punct(')') => paren_depth = paren_depth.saturating_sub(1),
            CredTok::Word(w) if paren_depth == 0 => {
                if w == "CASE" {
                    expr_case_depth += 1;
                } else if w == "END" && expr_case_depth > 0 {
                    expr_case_depth -= 1;
                } else if expr_case_depth == 0 && w == target_kw {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_mariadb_cred_prefixes(mut toks: &[CredTok]) -> &[CredTok] {
    loop {
        let next = strip_mariadb_set_statement_tokens(toks);
        if next.len() != toks.len() {
            toks = next;
            continue;
        }
        if let [
            CredTok::Word(_) | CredTok::QuotedIdent(_) | CredTok::DoubleQuoted(_),
            CredTok::Punct(':'),
            rest @ ..,
        ] = toks
            && matches!(
                rest.first(),
                Some(CredTok::Word(w))
                    if matches!(w.as_str(), "BEGIN" | "LOOP" | "WHILE" | "REPEAT" | "FOR")
            )
        {
            toks = rest;
            continue;
        }
        if let [
            CredTok::Word(a),
            CredTok::Word(b),
            CredTok::Word(c),
            rest @ ..,
        ] = toks
            && a == "BEGIN"
            && b == "NOT"
            && c == "ATOMIC"
        {
            toks = rest;
            continue;
        }
        if let [CredTok::Word(a), rest @ ..] = toks
            && a == "BEGIN"
            && !matches!(rest.first(), Some(CredTok::Word(w)) if w == "WORK")
        {
            toks = rest;
            continue;
        }
        if let [CredTok::Word(a), rest @ ..] = toks
            && matches!(a.as_str(), "ELSE" | "LOOP" | "REPEAT")
        {
            toks = rest;
            continue;
        }
        if let [CredTok::Word(a), rest @ ..] = toks
            && matches!(a.as_str(), "IF" | "ELSEIF" | "CASE" | "WHEN")
            && let Some(then_idx) = find_cred_top_level_kw(rest, "THEN")
        {
            toks = &rest[then_idx + 1..];
            continue;
        }
        if let [CredTok::Word(a), rest @ ..] = toks
            && (a == "WHILE" || a == "FOR")
            && let Some(do_idx) = find_cred_top_level_kw(rest, "DO")
        {
            toks = &rest[do_idx + 1..];
            continue;
        }
        if let [
            CredTok::Word(a),
            CredTok::Word(action),
            CredTok::Word(h),
            CredTok::Word(f),
            rest @ ..,
        ] = toks
            && a == "DECLARE"
            && matches!(action.as_str(), "CONTINUE" | "EXIT" | "UNDO")
            && h == "HANDLER"
            && f == "FOR"
        {
            let mut rest = rest;
            let matched = loop {
                let next = match rest {
                    [
                        CredTok::Word(s),
                        CredTok::Word(v),
                        CredTok::Literal(_) | CredTok::DoubleQuoted(_),
                        tail @ ..,
                    ] if s == "SQLSTATE" && v == "VALUE" => tail,
                    [
                        CredTok::Word(s),
                        CredTok::Literal(_) | CredTok::DoubleQuoted(_),
                        tail @ ..,
                    ] if s == "SQLSTATE" => tail,
                    [CredTok::Word(n), CredTok::Word(f2), tail @ ..]
                        if n == "NOT" && f2 == "FOUND" =>
                    {
                        tail
                    }
                    [
                        CredTok::Word(_) | CredTok::QuotedIdent(_) | CredTok::DoubleQuoted(_),
                        tail @ ..,
                    ] => tail,
                    [CredTok::Number(_) | CredTok::Other, ..] => {
                        let digits_len = rest
                            .iter()
                            .take_while(|t| matches!(t, CredTok::Number(_) | CredTok::Other))
                            .count();
                        &rest[digits_len..]
                    }
                    _ => break false,
                };
                rest = next;
                if let Some(tail) = rest.strip_prefix(&[CredTok::Punct(',')]) {
                    rest = tail;
                } else {
                    break true;
                }
            };
            if matched {
                toks = rest;
                continue;
            }
        }
        break;
    }
    toks
}

const MAX_CRED_EXPR_BYTES: usize = 16 * 1024;

pub(super) struct CredTokIndex<'a> {
    pub(super) toks: &'a [CredTok],
    pub(super) matching_close: Vec<usize>,
}

impl<'a> CredTokIndex<'a> {
    pub(super) fn new(toks: &'a [CredTok]) -> Self {
        let mut matching_close = vec![0usize; toks.len()];
        let mut stack: Vec<(usize, char)> = Vec::new();
        let mut open_parens = 0usize;
        let mut open_brackets = 0usize;
        for (idx, tok) in toks.iter().enumerate() {
            match tok {
                CredTok::Punct('(') => {
                    matching_close[idx] = usize::MAX;
                    stack.push((idx, ')'));
                    open_parens += 1;
                }
                CredTok::Punct('[') => {
                    matching_close[idx] = usize::MAX;
                    stack.push((idx, ']'));
                    open_brackets += 1;
                }
                CredTok::Punct(')') if open_parens > 0 => {
                    while let Some((open_idx, expected_close)) = stack.pop() {
                        if expected_close == ')' {
                            open_parens -= 1;
                            matching_close[open_idx] = idx;
                            break;
                        }
                        open_brackets -= 1;
                    }
                }
                CredTok::Punct(']') if open_brackets > 0 => {
                    while let Some((open_idx, expected_close)) = stack.pop() {
                        if expected_close == ']' {
                            open_brackets -= 1;
                            matching_close[open_idx] = idx;
                            break;
                        }
                        open_parens -= 1;
                    }
                }
                _ => {}
            }
        }
        Self {
            toks,
            matching_close,
        }
    }

    pub(super) fn strip_wrapping_parens(&self, mut range: std::ops::Range<usize>) -> std::ops::Range<usize> {
        while range.start + 1 < range.end
            && matches!(self.toks[range.start], CredTok::Punct('('))
            && self.matching_close[range.start] == range.end - 1
        {
            range.start += 1;
            range.end -= 1;
        }
        range
    }

    fn is_single_call(&self, open_paren: usize, close_paren: usize) -> bool {
        open_paren < self.toks.len()
            && close_paren < self.toks.len()
            && matches!(self.toks[open_paren], CredTok::Punct('('))
            && self.matching_close[open_paren] == close_paren
    }

    fn skip_balanced(&self, idx: usize, end: usize) -> usize {
        if matches!(self.toks.get(idx), Some(CredTok::Punct('(' | '['))) {
            let close = self.matching_close[idx];
            if close < end {
                return close + 1;
            }
            return end;
        }
        idx + 1
    }

    pub(super) fn split_top_level_commas(&self, range: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
        let mut parts = Vec::new();
        let mut part_start = range.start;
        let mut idx = range.start;
        while idx < range.end {
            match self.toks[idx] {
                CredTok::Punct('(' | '[') => idx = self.skip_balanced(idx, range.end),
                CredTok::Punct(',') => {
                    parts.push(part_start..idx);
                    idx += 1;
                    part_start = idx;
                }
                _ => idx += 1,
            }
        }
        parts.push(part_start..range.end);
        parts
    }

    fn find_top_level_kw(&self, range: std::ops::Range<usize>, target_kw: &str) -> Option<usize> {
        let mut case_depth = 0usize;
        let mut idx = range.start;
        while idx < range.end {
            match &self.toks[idx] {
                CredTok::Punct('(' | '[') => {
                    idx = self.skip_balanced(idx, range.end);
                    continue;
                }
                CredTok::Word(w) => {
                    if w == "CASE" {
                        case_depth += 1;
                    } else if w == "END" && case_depth > 0 {
                        case_depth -= 1;
                    } else if case_depth == 0 && w == target_kw {
                        return Some(idx);
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        None
    }

    fn pg_split_last_top_level_type_cast(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
        let mut last_cast_idx = None;
        let mut idx = range.start;
        while idx < range.end {
            match self.toks[idx] {
                CredTok::Punct('(' | '[') => {
                    idx = self.skip_balanced(idx, range.end);
                    continue;
                }
                CredTok::Punct('|')
                    if idx + 1 < range.end
                        && matches!(self.toks[idx + 1], CredTok::Punct('|')) =>
                {
                    return None;
                }
                CredTok::Punct(':')
                    if idx + 1 < range.end
                        && matches!(self.toks[idx + 1], CredTok::Punct(':')) =>
                {
                    last_cast_idx = Some(idx);
                    idx += 2;
                    continue;
                }
                _ => {}
            }
            idx += 1;
        }
        let idx = last_cast_idx?;
        if idx == range.start {
            return None;
        }
        Some((range.start..idx, (idx + 2)..range.end))
    }
}

fn decode_hex_sql_bytes(hex: &str, budget: &mut CredEvalBudget) -> Option<Vec<u8>> {
    let hex = hex.trim();
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte_len = hex.len().div_ceil(2);
    if byte_len > MAX_CRED_EXPR_BYTES {
        budget.mark_exhausted();
        return None;
    }
    budget.charge_bytes(byte_len)?;
    let mut bytes = Vec::with_capacity(byte_len);
    let mut idx = 0usize;
    if hex.len() % 2 == 1 {
        let b = u8::from_str_radix(&hex[..1], 16).ok()?;
        bytes.push(b);
        idx = 1;
    }
    while idx < hex.len() {
        let b = u8::from_str_radix(&hex[idx..idx + 2], 16).ok()?;
        bytes.push(b);
        idx += 2;
    }
    Some(bytes)
}

fn decode_hex_sql_string(hex: &str, budget: &mut CredEvalBudget) -> Option<String> {
    decode_hex_sql_bytes(hex, budget).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

const MAX_CRED_EXPR_CANDIDATES: usize = 16;
const MAX_CRED_STMT_EVAL_STEPS: usize = 256;
const MAX_CRED_STMT_WORK_BYTES: usize = 128 * 1024;
const MAX_CRED_STMT_RECURSIVE_CALLS: usize = 32;
const MAX_CRED_TOTAL_EVAL_STEPS: usize = 2048;
const MAX_CRED_TOTAL_WORK_BYTES: usize = 1024 * 1024;
const MAX_CRED_TOTAL_RECURSIVE_CALLS: usize = 64;

struct CredEvalBudget {
    stmt_steps: usize,
    stmt_work_bytes: usize,
    stmt_recursive_calls: usize,
    stmt_exhausted: bool,
    total_steps: usize,
    total_work_bytes: usize,
    total_recursive_calls: usize,
    total_exhausted: bool,
}

impl CredEvalBudget {
    const fn new() -> Self {
        Self {
            stmt_steps: 0,
            stmt_work_bytes: 0,
            stmt_recursive_calls: 0,
            stmt_exhausted: false,
            total_steps: 0,
            total_work_bytes: 0,
            total_recursive_calls: 0,
            total_exhausted: false,
        }
    }

    const fn begin_stmt(&mut self) {
        self.stmt_steps = 0;
        self.stmt_work_bytes = 0;
        self.stmt_recursive_calls = 0;
        self.stmt_exhausted = false;
    }

    const fn mark_exhausted(&mut self) {
        self.stmt_exhausted = true;
    }

    const fn is_exhausted(&self) -> bool {
        self.stmt_exhausted || self.total_exhausted
    }

    fn charge_step(&mut self) -> Option<()> {
        self.stmt_steps = self.stmt_steps.saturating_add(1);
        self.total_steps = self.total_steps.saturating_add(1);
        if self.total_steps > MAX_CRED_TOTAL_EVAL_STEPS {
            self.total_exhausted = true;
            return None;
        }
        if self.stmt_steps > MAX_CRED_STMT_EVAL_STEPS {
            self.stmt_exhausted = true;
            return None;
        }
        Some(())
    }

    fn charge_bytes(&mut self, bytes: usize) -> Option<()> {
        self.stmt_work_bytes = self.stmt_work_bytes.saturating_add(bytes);
        self.total_work_bytes = self.total_work_bytes.saturating_add(bytes);
        if self.total_work_bytes > MAX_CRED_TOTAL_WORK_BYTES {
            self.total_exhausted = true;
            return None;
        }
        if self.stmt_work_bytes > MAX_CRED_STMT_WORK_BYTES {
            self.stmt_exhausted = true;
            return None;
        }
        Some(())
    }

    fn charge_recursive_call(&mut self) -> Option<()> {
        self.stmt_recursive_calls = self.stmt_recursive_calls.saturating_add(1);
        self.total_recursive_calls = self.total_recursive_calls.saturating_add(1);
        if self.total_recursive_calls > MAX_CRED_TOTAL_RECURSIVE_CALLS {
            self.total_exhausted = true;
            return None;
        }
        if self.stmt_recursive_calls > MAX_CRED_STMT_RECURSIVE_CALLS {
            self.stmt_exhausted = true;
            return None;
        }
        Some(())
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle_upper: &[u8]) -> bool {
    let bytes = haystack.as_bytes();
    bytes
        .windows(needle_upper.len())
        .any(|win| win.eq_ignore_ascii_case(needle_upper))
}

fn mysql_inner_sql_may_set_credentials(sql: &str) -> bool {
    const NEEDLES: [&[u8]; 10] = [
        b"PASSWORD",
        b"PASSWD",
        b"SECRET",
        b"IDENTIFIED",
        b"REPLACE",
        b"PREPARE",
        b"EXECUTE",
        b"SET",
        b"/*!",
        b"/*M!",
    ];
    NEEDLES
        .iter()
        .any(|needle| contains_ascii_ignore_case(sql, needle))
}

fn mysql_expr_may_produce_sql(toks: &[CredTok], ansi_quotes: bool) -> bool {
    toks.iter().any(|tok| match tok {
        CredTok::Literal(_) | CredTok::HexLiteral(_) => true,
        CredTok::DoubleQuoted(_) => !ansi_quotes,
        CredTok::Word(w) => w == "CHAR",
        _ => false,
    })
}

fn mysql_expr_has_string_literal(toks: &[CredTok], ansi_quotes: bool) -> bool {
    toks.iter().any(|t| {
        matches!(t, CredTok::Literal(_) | CredTok::HexLiteral(_))
            || (!ansi_quotes && matches!(t, CredTok::DoubleQuoted(_)))
    })
}

fn push_unique_cred_candidate(
    out: &mut Vec<String>,
    cand: String,
    budget: &mut CredEvalBudget,
) -> Option<()> {
    if cand.len() > MAX_CRED_EXPR_BYTES {
        budget.mark_exhausted();
        return None;
    }
    budget.charge_bytes(cand.len())?;
    if !out.contains(&cand) {
        if out.len() >= MAX_CRED_EXPR_CANDIDATES {
            budget.mark_exhausted();
            return None;
        }
        out.push(cand);
    }
    Some(())
}

fn bounded_replace(
    haystack: &str,
    from: &str,
    to: &str,
    max_bytes: usize,
    budget: &mut CredEvalBudget,
) -> Option<String> {
    budget.charge_bytes(haystack.len())?;
    if haystack.len() > max_bytes {
        budget.mark_exhausted();
        return None;
    }
    if from.is_empty() {
        budget.charge_bytes(haystack.len())?;
        return Some(haystack.to_owned());
    }
    let mut out = String::new();
    let mut last = 0usize;
    for (idx, _) in haystack.match_indices(from) {
        budget.charge_step()?;
        let chunk = &haystack[last..idx];
        let Some(next_len) = out.len().checked_add(chunk.len()).and_then(|n| n.checked_add(to.len())) else {
            budget.mark_exhausted();
            return None;
        };
        if next_len > max_bytes {
            budget.mark_exhausted();
            return None;
        }
        out.push_str(chunk);
        out.push_str(to);
        last = idx + from.len();
    }
    let tail = &haystack[last..];
    let Some(final_len) = out.len().checked_add(tail.len()) else {
        budget.mark_exhausted();
        return None;
    };
    if final_len > max_bytes {
        budget.mark_exhausted();
        return None;
    }
    out.push_str(tail);
    budget.charge_bytes(out.len())?;
    Some(out)
}

fn combine_cred_expr_parts(
    lists: Vec<Vec<String>>,
    sep: &str,
    budget: &mut CredEvalBudget,
) -> Option<Vec<String>> {
    let mut acc = vec![String::new()];
    for (pos, vals) in lists.into_iter().enumerate() {
        if vals.is_empty() {
            return None;
        }
        let sep_len = if pos > 0 { sep.len() } else { 0 };
        let mut next = Vec::new();
        for prefix in &acc {
            for val in &vals {
                budget.charge_step()?;
                let Some(total) = prefix
                    .len()
                    .checked_add(sep_len)
                    .and_then(|n| n.checked_add(val.len()))
                else {
                    budget.mark_exhausted();
                    return None;
                };
                if total > MAX_CRED_EXPR_BYTES {
                    budget.mark_exhausted();
                    return None;
                }
                let mut combined = String::with_capacity(total);
                combined.push_str(prefix);
                if pos > 0 {
                    combined.push_str(sep);
                }
                combined.push_str(val);
                push_unique_cred_candidate(&mut next, combined, budget)?;
            }
        }
        acc = next;
    }
    Some(acc)
}

#[derive(Clone, Copy)]
struct MysqlCredEvalOpts {
    ansi_quotes: bool,
    allow_unresolved_non_literal_branch: bool,
    strict_concat: bool,
}

fn extract_cred_case_branches(
    index: &CredTokIndex<'_>,
    range: std::ops::Range<usize>,
) -> Option<Vec<std::ops::Range<usize>>> {
    let mut case_depth = 0isize;
    let mut branch_start: Option<usize> = None;
    let mut branches = Vec::new();
    let mut idx = range.start;
    while idx < range.end {
        match &index.toks[idx] {
            CredTok::Punct('(' | '[') => {
                let close = index.matching_close[idx];
                if close >= range.end {
                    return None;
                }
                idx = close + 1;
                continue;
            }
            CredTok::Punct(')' | ']') => return None,
            CredTok::Word(w) => {
                if w == "CASE" {
                    case_depth += 1;
                } else if w == "END" {
                    case_depth -= 1;
                    if case_depth < 0 {
                        return None;
                    }
                } else if case_depth == 0 {
                    if w == "WHEN" || w == "ELSE" {
                        if let Some(start) = branch_start.take() {
                            branches.push(start..idx);
                        }
                        if w == "ELSE" {
                            branch_start = Some(idx + 1);
                        }
                    } else if w == "THEN" && branch_start.is_none() {
                        branch_start = Some(idx + 1);
                    }
                }
            }
            _ => {}
        }
        idx += 1;
    }
    if case_depth != 0 {
        return None;
    }
    if let Some(start) = branch_start {
        branches.push(start..range.end);
    }
    (!branches.is_empty()).then_some(branches)
}

fn eval_cred_branches(
    index: &CredTokIndex<'_>,
    branches: &[std::ops::Range<usize>],
    opts: MysqlCredEvalOpts,
    depth: usize,
    budget: &mut CredEvalBudget,
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for branch in branches {
        budget.charge_step()?;
        if matches!(&index.toks[branch.clone()], [CredTok::Word(w)] if w == "NULL") {
            continue;
        }
        match mysql_eval_cred_sql_expr_candidates(index, branch.clone(), opts, depth + 1, budget) {
            Some(vals) => {
                for val in vals {
                    push_unique_cred_candidate(&mut out, val, budget)?;
                }
            }
            None => {
                if !budget.is_exhausted()
                    && opts.allow_unresolved_non_literal_branch
                    && !mysql_expr_has_string_literal(&index.toks[branch.clone()], opts.ansi_quotes)
                {
                    continue;
                }
                return None;
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn eval_mysql_concat_args(
    index: &CredTokIndex<'_>,
    args: &[std::ops::Range<usize>],
    seps: Option<Vec<String>>,
    opts: MysqlCredEvalOpts,
    depth: usize,
    budget: &mut CredEvalBudget,
) -> Option<Vec<String>> {
    if args.is_empty() {
        return None;
    }
    if opts.strict_concat {
        let strict_arg_opts = MysqlCredEvalOpts {
            allow_unresolved_non_literal_branch: false,
            ..opts
        };
        let mut lists = Vec::with_capacity(args.len());
        for arg in args {
            lists.push(mysql_eval_cred_sql_expr_candidates(
                index,
                arg.clone(),
                strict_arg_opts,
                depth + 1,
                budget,
            )?);
        }
        return match seps {
            None => combine_cred_expr_parts(lists, "", budget),
            Some(sep_list) => {
                let mut out = Vec::new();
                for sep in &sep_list {
                    for cand in combine_cred_expr_parts(lists.clone(), sep, budget)? {
                        push_unique_cred_candidate(&mut out, cand, budget)?;
                    }
                }
                (!out.is_empty()).then_some(out)
            }
        };
    }

    let mut any_const = false;
    let mut unresolved_count = 0usize;
    let mut resolved = Vec::with_capacity(args.len());
    for arg in args {
        if let Some(vals) =
            mysql_eval_cred_sql_expr_candidates(index, arg.clone(), opts, depth + 1, budget)
        {
            any_const = true;
            resolved.push(Some(vals));
        } else if budget.is_exhausted()
            || mysql_expr_has_string_literal(&index.toks[arg.clone()], opts.ansi_quotes)
        {
            return None;
        } else {
            unresolved_count += 1;
            resolved.push(None);
        }
    }
    if !any_const {
        return None;
    }

    let sep_vals = seps.unwrap_or_else(|| vec![String::new()]);
    let combine_resolved =
        |budget: &mut CredEvalBudget, slot_fn: &dyn Fn() -> Vec<String>| -> Option<Vec<String>> {
            let lists: Vec<Vec<String>> = resolved
                .iter()
                .map(|entry| entry.as_ref().cloned().unwrap_or_else(slot_fn))
                .collect();
            let mut out = Vec::new();
            for sep in &sep_vals {
                for cand in combine_cred_expr_parts(lists.clone(), sep, budget)? {
                    push_unique_cred_candidate(&mut out, cand, budget)?;
                }
            }
            (!out.is_empty()).then_some(out)
        };

    if unresolved_count == 0 {
        return combine_resolved(budget, &|| vec![String::new()]);
    }
    let per_slot_combos = resolved
        .iter()
        .try_fold(sep_vals.len(), |acc, entry| {
            acc.checked_mul(entry.as_ref().map_or(2, Vec::len))
        });
    if unresolved_count <= 3
        && per_slot_combos.is_some_and(|n| n <= MAX_CRED_EXPR_CANDIDATES)
        && let Some(cands) =
            combine_resolved(budget, &|| vec![" __TV_EXPR__ ".to_owned(), "'".to_owned()])
    {
        return Some(cands);
    }

    let mut out = Vec::new();
    for placeholder in [" __TV_EXPR__ ", "'"] {
        if let Some(cands) = combine_resolved(budget, &|| vec![placeholder.to_owned()]) {
            for cand in cands {
                push_unique_cred_candidate(&mut out, cand, budget)?;
            }
        } else if budget.is_exhausted() {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn eval_mysql_char_candidates(
    index: &CredTokIndex<'_>,
    inner: std::ops::Range<usize>,
    budget: &mut CredEvalBudget,
) -> Option<Vec<String>> {
    budget.charge_step()?;
    if inner.is_empty() {
        return None;
    }
    let mut args = index.split_top_level_commas(inner);
    if let Some(last) = args.last_mut()
        && let Some(using_idx) = index.find_top_level_kw(last.clone(), "USING")
    {
        last.end = using_idx;
    }
    let mut out_bytes = Vec::new();
    for arg in args {
        budget.charge_step()?;
        let arg = index.strip_wrapping_parens(arg);
        match &index.toks[arg] {
            [CredTok::Word(w)] if w == "NULL" => {}
            [CredTok::Number(num_str)] => {
                let val: u64 = num_str.parse().ok()?;
                if val == 0 {
                    if out_bytes.len() >= MAX_CRED_EXPR_BYTES {
                        budget.mark_exhausted();
                        return None;
                    }
                    out_bytes.push(0);
                } else {
                    let be = val.to_be_bytes();
                    let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len());
                    let chunk = &be[first_nz..];
                    if out_bytes
                        .len()
                        .checked_add(chunk.len())
                        .is_none_or(|n| n > MAX_CRED_EXPR_BYTES)
                    {
                        budget.mark_exhausted();
                        return None;
                    }
                    out_bytes.extend_from_slice(chunk);
                }
            }
            [CredTok::HexLiteral(hex)] => {
                let chunk = decode_hex_sql_bytes(hex, budget)?;
                if out_bytes
                    .len()
                    .checked_add(chunk.len())
                    .is_none_or(|n| n > MAX_CRED_EXPR_BYTES)
                {
                    budget.mark_exhausted();
                    return None;
                }
                out_bytes.extend_from_slice(&chunk);
            }
            _ => return None,
        }
    }
    let s = String::from_utf8_lossy(&out_bytes).into_owned();
    if s.len() > MAX_CRED_EXPR_BYTES {
        budget.mark_exhausted();
        return None;
    }
    budget.charge_bytes(s.len())?;
    Some(vec![s])
}

fn eval_mysql_trim_candidates(
    index: &CredTokIndex<'_>,
    inner: std::ops::Range<usize>,
    opts: MysqlCredEvalOpts,
    depth: usize,
    budget: &mut CredEvalBudget,
) -> Option<Vec<String>> {
    #[derive(Clone, Copy)]
    enum TrimDir {
        Both,
        Leading,
        Trailing,
    }
    let (dir, rem_range, target_range) =
        if let Some(from_idx) = index.find_top_level_kw(inner.clone(), "FROM") {
            let spec_range = inner.start..from_idx;
            let (dir, rem) = match &index.toks[spec_range.clone()] {
                [CredTok::Word(k), ..] if k == "LEADING" => {
                    (TrimDir::Leading, (spec_range.start + 1)..spec_range.end)
                }
                [CredTok::Word(k), ..] if k == "TRAILING" => {
                    (TrimDir::Trailing, (spec_range.start + 1)..spec_range.end)
                }
                [CredTok::Word(k), ..] if k == "BOTH" => {
                    (TrimDir::Both, (spec_range.start + 1)..spec_range.end)
                }
                _ => (TrimDir::Both, spec_range),
            };
            (dir, (!rem.is_empty()).then_some(rem), (from_idx + 1)..inner.end)
        } else {
            (TrimDir::Both, None, inner)
        };
    let targets = mysql_eval_cred_sql_expr_candidates(index, target_range, opts, depth + 1, budget)?;
    let rems = if let Some(tok_range) = rem_range {
        mysql_eval_cred_sql_expr_candidates(index, tok_range, opts, depth + 1, budget)?
    } else {
        vec![" ".to_owned()]
    };
    let mut out = Vec::new();
    for t in &targets {
        for r in &rems {
            budget.charge_step()?;
            let mut s = t.as_str();
            if !r.is_empty() {
                if matches!(dir, TrimDir::Both | TrimDir::Leading) {
                    while let Some(rest) = s.strip_prefix(r.as_str()) {
                        s = rest;
                    }
                }
                if matches!(dir, TrimDir::Both | TrimDir::Trailing) {
                    while let Some(rest) = s.strip_suffix(r.as_str()) {
                        s = rest;
                    }
                }
            }
            push_unique_cred_candidate(&mut out, s.to_owned(), budget)?;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn map_cred_candidates(
    vals: Vec<String>,
    budget: &mut CredEvalBudget,
    f: impl Fn(String) -> Option<String>,
) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(vals.len());
    for val in vals {
        budget.charge_step()?;
        let transformed = f(val)?;
        push_unique_cred_candidate(&mut out, transformed, budget)?;
    }
    (!out.is_empty()).then_some(out)
}

fn apply_mysql_cast_type(val: String, type_toks: &[CredTok]) -> Option<String> {
    let [CredTok::Word(ty), rest @ ..] = type_toks else {
        return None;
    };
    match ty.as_str() {
        "CHAR" | "NCHAR" => match rest {
            [CredTok::Punct('('), CredTok::Number(n_str), CredTok::Punct(')'), ..] => {
                let n: usize = n_str.parse().ok()?;
                Some(val.chars().take(n).collect())
            }
            _ if !matches!(rest.first(), Some(CredTok::Punct('('))) => Some(val),
            _ => None,
        },
        "BINARY" => match rest {
            [] => Some(val),
            [CredTok::Punct('('), CredTok::Number(n_str), CredTok::Punct(')')] => {
                let n: usize = n_str.parse().ok()?;
                if n <= val.len() {
                    Some(String::from_utf8_lossy(&val.as_bytes()[..n]).into_owned())
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn mysql_eval_cred_sql_expr_candidates(
    index: &CredTokIndex<'_>,
    range: std::ops::Range<usize>,
    opts: MysqlCredEvalOpts,
    depth: usize,
    budget: &mut CredEvalBudget,
) -> Option<Vec<String>> {
    budget.charge_step()?;
    if depth >= MAX_SQL_MODE_EXPR_DEPTH {
        budget.mark_exhausted();
        return None;
    }
    let range = index.strip_wrapping_parens(range);
    if range.is_empty() {
        return None;
    }
    let toks = &index.toks[range.clone()];
    if range.len() >= 2
        && matches!(&toks[0], CredTok::Word(c) if c == "CASE")
        && matches!(&toks[range.len() - 1], CredTok::Word(e) if e == "END")
        && let Some(branches) =
            extract_cred_case_branches(index, (range.start + 1)..(range.end - 1))
    {
        return eval_cred_branches(index, &branches, opts, depth, budget);
    }
    if range.len() >= 3
        && let CredTok::Word(fn_name) = &toks[0]
        && index.is_single_call(range.start + 1, range.end - 1)
    {
        let inner = (range.start + 2)..(range.end - 1);
        match fn_name.as_str() {
            "CONCAT" => {
                let args = index.split_top_level_commas(inner);
                return eval_mysql_concat_args(index, &args, None, opts, depth, budget);
            }
            "CONCAT_WS" => {
                let args = index.split_top_level_commas(inner);
                let (sep_range, rest_args) = args.split_first()?;
                let sep_opts = if opts.strict_concat {
                    MysqlCredEvalOpts {
                        allow_unresolved_non_literal_branch: false,
                        ..opts
                    }
                } else {
                    opts
                };
                let seps = mysql_eval_cred_sql_expr_candidates(
                    index,
                    sep_range.clone(),
                    sep_opts,
                    depth + 1,
                    budget,
                )?;
                return eval_mysql_concat_args(index, rest_args, Some(seps), opts, depth, budget);
            }
            "CHAR" => return eval_mysql_char_candidates(index, inner, budget),
            "QUOTE" => {
                let vals =
                    mysql_eval_cred_sql_expr_candidates(index, inner, opts, depth + 1, budget)?;
                let mut out = Vec::with_capacity(vals.len());
                for val in vals {
                    budget.charge_step()?;
                    let quote_count = val.bytes().filter(|&b| b == b'\'').count();
                    let Some(needed) = val.len().checked_add(2).and_then(|n| n.checked_add(quote_count)) else {
                        budget.mark_exhausted();
                        return None;
                    };
                    if needed > MAX_CRED_EXPR_BYTES {
                        budget.mark_exhausted();
                        return None;
                    }
                    let escaped = val.replace('\'', "''");
                    push_unique_cred_candidate(&mut out, format!("'{escaped}'"), budget)?;
                }
                return (!out.is_empty()).then_some(out);
            }
            "UNHEX" => {
                let hexs =
                    mysql_eval_cred_sql_expr_candidates(index, inner, opts, depth + 1, budget)?;
                let mut out = Vec::with_capacity(hexs.len());
                for hex in hexs {
                    budget.charge_step()?;
                    let decoded = decode_hex_sql_string(&hex, budget)?;
                    push_unique_cred_candidate(&mut out, decoded, budget)?;
                }
                return (!out.is_empty()).then_some(out);
            }
            "CAST" => {
                let as_idx = index.find_top_level_kw(inner.clone(), "AS")?;
                let vals = mysql_eval_cred_sql_expr_candidates(
                    index,
                    inner.start..as_idx,
                    opts,
                    depth + 1,
                    budget,
                )?;
                return map_cred_candidates(vals, budget, |val| {
                    apply_mysql_cast_type(val, &index.toks[(as_idx + 1)..inner.end])
                });
            }
            "CONVERT" => {
                let mut idx = inner.start;
                let mut sep_idx = None;
                while idx < inner.end {
                    match &index.toks[idx] {
                        CredTok::Punct('(' | '[') => {
                            idx = index.skip_balanced(idx, inner.end);
                            continue;
                        }
                        CredTok::Word(w) if w == "USING" => {
                            sep_idx = Some(idx);
                            break;
                        }
                        CredTok::Punct(',') => {
                            sep_idx = Some(idx);
                            break;
                        }
                        _ => {}
                    }
                    idx += 1;
                }
                let sep_idx = sep_idx?;
                let vals = mysql_eval_cred_sql_expr_candidates(
                    index,
                    inner.start..sep_idx,
                    opts,
                    depth + 1,
                    budget,
                )?;
                if matches!(index.toks.get(sep_idx), Some(CredTok::Punct(','))) {
                    return map_cred_candidates(vals, budget, |val| {
                        apply_mysql_cast_type(val, &index.toks[(sep_idx + 1)..inner.end])
                    });
                }
                return Some(vals);
            }
            "LOWER" | "LCASE" => {
                let vals =
                    mysql_eval_cred_sql_expr_candidates(index, inner, opts, depth + 1, budget)?;
                return map_cred_candidates(vals, budget, |s| Some(s.to_ascii_lowercase()));
            }
            "UPPER" | "UCASE" => {
                let vals =
                    mysql_eval_cred_sql_expr_candidates(index, inner, opts, depth + 1, budget)?;
                return map_cred_candidates(vals, budget, |s| Some(s.to_ascii_uppercase()));
            }
            "LTRIM" => {
                let vals =
                    mysql_eval_cred_sql_expr_candidates(index, inner, opts, depth + 1, budget)?;
                return map_cred_candidates(vals, budget, |s| {
                    Some(s.trim_start_matches(' ').to_owned())
                });
            }
            "RTRIM" => {
                let vals =
                    mysql_eval_cred_sql_expr_candidates(index, inner, opts, depth + 1, budget)?;
                return map_cred_candidates(vals, budget, |s| {
                    Some(s.trim_end_matches(' ').to_owned())
                });
            }
            "TRIM" => return eval_mysql_trim_candidates(index, inner, opts, depth, budget),
            "REPLACE" => {
                let args = index.split_top_level_commas(inner);
                if args.len() != 3 {
                    return None;
                }
                let haystacks = mysql_eval_cred_sql_expr_candidates(
                    index,
                    args[0].clone(),
                    opts,
                    depth + 1,
                    budget,
                )?;
                let froms = mysql_eval_cred_sql_expr_candidates(
                    index,
                    args[1].clone(),
                    opts,
                    depth + 1,
                    budget,
                )?;
                let tos = mysql_eval_cred_sql_expr_candidates(
                    index,
                    args[2].clone(),
                    opts,
                    depth + 1,
                    budget,
                )?;
                let mut out = Vec::new();
                for h in &haystacks {
                    for f in &froms {
                        for t in &tos {
                            budget.charge_step()?;
                            let replaced =
                                bounded_replace(h, f, t, MAX_CRED_EXPR_BYTES, budget)?;
                            push_unique_cred_candidate(&mut out, replaced, budget)?;
                        }
                    }
                }
                return (!out.is_empty()).then_some(out);
            }
            "IF" => {
                let args = index.split_top_level_commas(inner);
                if args.len() != 3 {
                    return None;
                }
                return eval_cred_branches(
                    index,
                    &[args[1].clone(), args[2].clone()],
                    opts,
                    depth,
                    budget,
                );
            }
            "IFNULL" | "NULLIF" | "COALESCE" => {
                let args = index.split_top_level_commas(inner);
                if args.is_empty() {
                    return None;
                }
                return eval_cred_branches(index, &args, opts, depth, budget);
            }
            "ELT" => {
                let args = index.split_top_level_commas(inner);
                let (_, rest) = args.split_first()?;
                if rest.is_empty() {
                    return None;
                }
                return eval_cred_branches(index, rest, opts, depth, budget);
            }
            _ => return None,
        }
    }

    let mut out = String::new();
    let mut saw_atom = false;
    let mut idx = 0usize;
    while idx < toks.len() {
        let mut cur = idx;
        if let Some(CredTok::Word(w)) = toks.get(cur)
            && w.starts_with('_')
        {
            cur += 1;
        }
        let atom = match toks.get(cur)? {
            CredTok::Literal(s) => s.clone(),
            CredTok::DoubleQuoted(s) if !opts.ansi_quotes => s.clone(),
            CredTok::HexLiteral(h) => decode_hex_sql_string(h, budget)?,
            _ => return None,
        };
        if out
            .len()
            .checked_add(atom.len())
            .is_none_or(|n| n > MAX_CRED_EXPR_BYTES)
        {
            budget.mark_exhausted();
            return None;
        }
        budget.charge_bytes(atom.len())?;
        saw_atom = true;
        out.push_str(&atom);
        idx = cur + 1;
        if matches!(toks.get(idx), Some(CredTok::Word(w)) if w == "COLLATE")
            && matches!(
                toks.get(idx + 1),
                Some(CredTok::Word(_) | CredTok::QuotedIdent(_) | CredTok::DoubleQuoted(_))
            )
        {
            idx += 2;
        }
    }
    saw_atom.then(|| vec![out])
}

fn is_pg_secret_guc_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PRIMARY_CONNINFO" | "SSL_PASSPHRASE_COMMAND"
    ) || upper == "PASSWORD"
        || upper.ends_with("_PASSWORD")
        || upper == "PASSWD"
        || upper.ends_with("_PASSWD")
}

fn is_pg_guc_secret_value(rest: &[CredTok]) -> bool {
    let vals = match rest {
        [CredTok::Punct('='), vals @ ..] => vals,
        [CredTok::Word(op), vals @ ..] if op == "TO" => vals,
        _ => return false,
    };
    let Some(first) = vals.first() else {
        return false;
    };
    if matches!(first, CredTok::Word(w) if w == "DEFAULT") {
        return false;
    }
    matches!(
        first,
        CredTok::Literal(_)
            | CredTok::TypedLiteral(_)
            | CredTok::HexLiteral(_)
            | CredTok::DoubleQuoted(_)
            | CredTok::Word(_)
            | CredTok::Number(_)
            | CredTok::Other
    )
}

fn parse_pg_guc_name(toks: &[CredTok]) -> Option<(&str, &[CredTok])> {
    let (first, mut rest) = match toks {
        [CredTok::Word(w) | CredTok::DoubleQuoted(w), rest @ ..] => (w.as_str(), rest),
        _ => return None,
    };
    let mut param_name = first.rsplit('.').next().unwrap_or(first);
    while let [
        CredTok::Punct('.'),
        CredTok::Word(next) | CredTok::DoubleQuoted(next),
        tail @ ..,
    ] = rest
    {
        param_name = next.rsplit('.').next().unwrap_or(next.as_str());
        rest = tail;
    }
    Some((param_name, rest))
}

fn pg_clause_sets_credential_guc(assign: &[CredTok]) -> bool {
    let Some((param_name, rest)) = parse_pg_guc_name(assign) else {
        return false;
    };
    is_pg_secret_guc_name(param_name) && is_pg_guc_secret_value(rest)
}

fn pg_sets_credential_guc(toks: &[CredTok]) -> bool {
    match toks {
        [CredTok::Word(a), CredTok::Word(b), CredTok::Word(c), rest @ ..]
            if a == "ALTER" && b == "SYSTEM" && c == "SET" =>
        {
            return pg_clause_sets_credential_guc(rest);
        }
        [CredTok::Word(a), CredTok::Word(b), rest @ ..]
            if a == "SET" && (b == "SESSION" || b == "LOCAL") =>
        {
            return pg_clause_sets_credential_guc(rest);
        }
        [CredTok::Word(a), rest @ ..] if a == "SET" => {
            return pg_clause_sets_credential_guc(rest);
        }
        _ => {}
    }

    let scan_tail = match toks {
        [CredTok::Word(a), CredTok::Word(b), rest @ ..]
            if a == "ALTER"
                && matches!(
                    b.as_str(),
                    "DATABASE" | "ROLE" | "USER" | "FUNCTION" | "PROCEDURE" | "ROUTINE"
                ) =>
        {
            Some(rest)
        }
        [CredTok::Word(a), CredTok::Word(b), rest @ ..]
            if a == "CREATE" && (b == "FUNCTION" || b == "PROCEDURE") =>
        {
            Some(rest)
        }
        [
            CredTok::Word(a),
            CredTok::Word(b),
            CredTok::Word(c),
            CredTok::Word(d),
            rest @ ..,
        ] if a == "CREATE"
            && b == "OR"
            && c == "REPLACE"
            && (d == "FUNCTION" || d == "PROCEDURE") =>
        {
            Some(rest)
        }
        _ => None,
    };

    let Some(rest) = scan_tail else {
        return false;
    };
    let mut depth = 0usize;
    let mut bracket_depth = 0usize;
    for (idx, tok) in rest.iter().enumerate() {
        match tok {
            CredTok::Punct('(') => depth += 1,
            CredTok::Punct(')') => depth = depth.saturating_sub(1),
            CredTok::Punct('[') => bracket_depth += 1,
            CredTok::Punct(']') => bracket_depth = bracket_depth.saturating_sub(1),
            CredTok::Word(w)
                if depth == 0
                    && bracket_depth == 0
                    && w == "SET"
                    && pg_clause_sets_credential_guc(&rest[idx + 1..]) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn is_pg_catalog_schema_tok(tok: &CredTok) -> bool {
    match tok {
        CredTok::Word(s) => s == "PG_CATALOG",
        CredTok::DoubleQuoted(s) => s == "pg_catalog",
        _ => false,
    }
}

fn is_pg_unbounded_text_type_toks(toks: &[CredTok], allow_multiword_sql: bool) -> bool {
    match toks {
        [CredTok::Word(w)] => w == "TEXT" || w == "VARCHAR",
        [CredTok::DoubleQuoted(s)] => s == "text" || s == "varchar",
        [CredTok::Word(c), CredTok::Word(v)] if allow_multiword_sql => {
            c == "CHARACTER" && v == "VARYING"
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PgTextCastScope {
    UnqualifiedOrPgCatalog,
    PgCatalogOnly,
}

fn is_pg_non_truncating_text_cast(type_toks: &[CredTok], scope: PgTextCastScope) -> bool {
    let (has_schema, rest) = match type_toks {
        [schema, CredTok::Punct('.'), tail @ ..] if is_pg_catalog_schema_tok(schema) => {
            (true, tail)
        }
        _ => match scope {
            PgTextCastScope::UnqualifiedOrPgCatalog => (false, type_toks),
            PgTextCastScope::PgCatalogOnly => return false,
        },
    };
    is_pg_unbounded_text_type_toks(rest, !has_schema)
        || matches!(rest, [CredTok::Word(ty)] if ty == "UNKNOWN")
        || matches!(rest, [CredTok::DoubleQuoted(ty)] if ty == "unknown")
}

pub(super) fn pg_expr_is_null(
    index: &CredTokIndex<'_>,
    range: std::ops::Range<usize>,
    depth: usize,
) -> bool {
    if depth >= MAX_SQL_MODE_EXPR_DEPTH {
        return false;
    }
    let range = index.strip_wrapping_parens(range);
    if range.is_empty() {
        return false;
    }
    if matches!(&index.toks[range.clone()], [CredTok::Word(w)] if w == "NULL") {
        return true;
    }
    if let Some((expr_range, ty_range)) = index.pg_split_last_top_level_type_cast(range.clone()) {
        return is_pg_non_truncating_text_cast(&index.toks[ty_range], PgTextCastScope::UnqualifiedOrPgCatalog)
            && pg_expr_is_null(index, expr_range, depth + 1);
    }
    if range.len() >= 3
        && matches!(&index.toks[range.start], CredTok::Word(fn_name) if fn_name == "CAST")
        && index.is_single_call(range.start + 1, range.end - 1)
    {
        let inner = (range.start + 2)..(range.end - 1);
        if let Some(as_idx) = index.find_top_level_kw(inner.clone(), "AS") {
            return is_pg_non_truncating_text_cast(
                &index.toks[(as_idx + 1)..inner.end],
                PgTextCastScope::UnqualifiedOrPgCatalog,
            ) && pg_expr_is_null(index, inner.start..as_idx, depth + 1);
        }
    }
    false
}

pub(super) fn pg_eval_strict_string_literal(
    index: &CredTokIndex<'_>,
    mut range: std::ops::Range<usize>,
) -> Option<String> {
    let mut peel_steps = 0usize;
    loop {
        if peel_steps >= MAX_SQL_MODE_EXPR_DEPTH {
            return None;
        }
        peel_steps += 1;
        let prev = range.clone();
        range = index.strip_wrapping_parens(range);
        if range.is_empty() {
            return None;
        }
        if let Some((expr_range, type_range)) =
            index.pg_split_last_top_level_type_cast(range.clone())
        {
            if is_pg_non_truncating_text_cast(&index.toks[type_range], PgTextCastScope::PgCatalogOnly)
            {
                range = expr_range;
                continue;
            }
            return None;
        }
        if range.len() >= 3
            && matches!(&index.toks[range.start], CredTok::Word(fn_name) if fn_name == "CAST")
            && index.is_single_call(range.start + 1, range.end - 1)
        {
            let inner = (range.start + 2)..(range.end - 1);
            if let Some(as_idx) = index.find_top_level_kw(inner.clone(), "AS")
                && is_pg_non_truncating_text_cast(
                    &index.toks[(as_idx + 1)..inner.end],
                    PgTextCastScope::PgCatalogOnly,
                )
            {
                range = inner.start..as_idx;
                continue;
            }
            return None;
        }
        if range.len() >= 2
            && matches!(index.toks[range.end - 1], CredTok::Literal(_))
            && is_pg_non_truncating_text_cast(
                &index.toks[range.start..(range.end - 1)],
                PgTextCastScope::PgCatalogOnly,
            )
        {
            range = (range.end - 1)..range.end;
            continue;
        }
        if range == prev {
            break;
        }
    }
    let slice = &index.toks[range];
    if slice.is_empty() {
        return None;
    }
    let mut total_len = 0usize;
    for tok in slice {
        let CredTok::Literal(s) = tok else {
            return None;
        };
        total_len = total_len.checked_add(s.len())?;
        if total_len > MAX_CRED_EXPR_BYTES {
            return None;
        }
    }
    let mut out = String::with_capacity(total_len);
    for tok in slice {
        if let CredTok::Literal(s) = tok {
            out.push_str(s);
        }
    }
    Some(out)
}

fn pg_calls_set_config_secret(index: &CredTokIndex<'_>) -> bool {
    visit_set_config_calls(index.toks, |call| {
        if pg_expr_is_null(index, call.value, 0) {
            return std::ops::ControlFlow::Continue(());
        }
        match pg_eval_strict_string_literal(index, call.setting) {
            Some(name) => {
                let last_seg = name.rsplit('.').next().unwrap_or(&name);
                if is_pg_secret_guc_name(last_seg) {
                    return std::ops::ControlFlow::Break(true);
                }
                std::ops::ControlFlow::Continue(())
            }
            None => std::ops::ControlFlow::Break(true),
        }
    })
    .unwrap_or(false)
}

fn mysql_set_user_var_rhs_offset(slice: &[CredTok]) -> Option<usize> {
    if !matches!(slice.first(), Some(CredTok::Punct('@'))) {
        return None;
    }
    let after_name = match slice.get(1)? {
        CredTok::QuotedIdent(_) | CredTok::DoubleQuoted(_) | CredTok::Literal(_) => 2,
        CredTok::Word(_) | CredTok::Number(_) | CredTok::HexLiteral(_) | CredTok::Punct('.') => {
            let mut idx = 2;
            while matches!(
                slice.get(idx),
                Some(
                    CredTok::Word(_)
                        | CredTok::Number(_)
                        | CredTok::HexLiteral(_)
                        | CredTok::Punct('.')
                )
            ) {
                idx += 1;
            }
            idx
        }
        _ => return None,
    };
    match slice.get(after_name..) {
        Some([CredTok::Punct('='), ..]) => Some(after_name + 1),
        Some([CredTok::Punct(':'), CredTok::Punct('='), ..]) => Some(after_name + 2),
        _ => None,
    }
}

const MAX_CRED_RECURSION_DEPTH: usize = 4;

fn statement_sets_credentials(
    engine: DbEngine,
    mut toks: &[CredTok],
    mysql_mode: MysqlQuoteMode,
    outer_mode_known: bool,
    allow_placeholder: bool,
    depth: usize,
    budget: &mut CredEvalBudget,
) -> bool {
    if engine == DbEngine::Mysql {
        toks = strip_mariadb_cred_prefixes(toks);
    }
    if toks.is_empty() {
        return false;
    }
    if depth == 0 {
        budget.begin_stmt();
    }

    if engine == DbEngine::Mysql {
        let inner_mode = outer_mode_known.then_some(mysql_mode);
        if let [
            CredTok::Word(p),
            CredTok::Word(_) | CredTok::QuotedIdent(_) | CredTok::DoubleQuoted(_),
            CredTok::Word(from),
            expr @ ..,
        ] = toks
            && p == "PREPARE"
            && from == "FROM"
        {
            let may_produce_sql = mysql_expr_may_produce_sql(expr, mysql_mode.ansi_quotes);
            if depth >= MAX_CRED_RECURSION_DEPTH {
                if may_produce_sql {
                    budget.mark_exhausted();
                    return true;
                }
            } else {
                let index = CredTokIndex::new(toks);
                match mysql_eval_cred_sql_expr_candidates(
                    &index,
                    3..toks.len(),
                    MysqlCredEvalOpts {
                        ansi_quotes: mysql_mode.ansi_quotes,
                        allow_unresolved_non_literal_branch: true,
                        strict_concat: true,
                    },
                    0,
                    budget,
                ) {
                    Some(cands) => {
                        for inner_sql in cands {
                            if !mysql_inner_sql_may_set_credentials(&inner_sql) {
                                continue;
                            }
                            if budget.charge_recursive_call().is_none() {
                                return true;
                            }
                            if sql_sets_credentials_with_session_mode_depth(
                                DbEngine::Mysql,
                                &inner_sql,
                                SqlSessionMode::mysql(inner_mode),
                                false,
                                depth + 1,
                                budget,
                            ) {
                                return true;
                            }
                        }
                    }
                    None if may_produce_sql || budget.is_exhausted() => return true,
                    None => {}
                }
            }
        }
        if matches!(
            toks,
            [CredTok::Word(exec), CredTok::Word(imm), ..] if exec == "EXECUTE" && imm == "IMMEDIATE"
        ) {
            let index = CredTokIndex::new(toks);
            let rest_range = 2..toks.len();
            let using_idx = index.find_top_level_kw(rest_range.clone(), "USING");
            let expr_range = using_idx.map_or(rest_range, |idx| 2..idx);
            let expr = &toks[expr_range.clone()];
            let has_using_literal = using_idx.is_some_and(|idx| {
                toks[idx + 1..]
                    .iter()
                    .any(|t| is_cred_value_tok(DbEngine::Mysql, t, false))
            });
            let may_produce_sql =
                mysql_expr_may_produce_sql(expr, mysql_mode.ansi_quotes) || has_using_literal;
            if depth >= MAX_CRED_RECURSION_DEPTH {
                if may_produce_sql {
                    budget.mark_exhausted();
                    return true;
                }
            } else {
                match mysql_eval_cred_sql_expr_candidates(
                    &index,
                    expr_range,
                    MysqlCredEvalOpts {
                        ansi_quotes: mysql_mode.ansi_quotes,
                        allow_unresolved_non_literal_branch: !has_using_literal,
                        strict_concat: true,
                    },
                    0,
                    budget,
                ) {
                    Some(cands) => {
                        for inner_sql in cands {
                            if !mysql_inner_sql_may_set_credentials(&inner_sql) {
                                continue;
                            }
                            if budget.charge_recursive_call().is_none() {
                                return true;
                            }
                            if sql_sets_credentials_with_session_mode_depth(
                                DbEngine::Mysql,
                                &inner_sql,
                                SqlSessionMode::mysql(inner_mode),
                                has_using_literal,
                                depth + 1,
                                budget,
                            ) {
                                return true;
                            }
                        }
                    }
                    None if may_produce_sql || budget.is_exhausted() => return true,
                    None => {}
                }
            }
        }
        if matches!(toks.first(), Some(CredTok::Word(w)) if w == "SET")
            && toks[1..].iter().any(|t| matches!(t, CredTok::Punct('@')))
        {
            let index = CredTokIndex::new(toks);
            for assign_range in index.split_top_level_commas(1..toks.len()) {
                let Some(offset) = mysql_set_user_var_rhs_offset(&toks[assign_range.clone()]) else {
                    continue;
                };
                let rhs_range =
                    index.strip_wrapping_parens((assign_range.start + offset)..assign_range.end);
                let direct_literal = match &toks[rhs_range.clone()] {
                    [CredTok::Literal(s)] => Some(s.as_str()),
                    [CredTok::DoubleQuoted(s)] if !mysql_mode.ansi_quotes => Some(s.as_str()),
                    _ => None,
                };
                if let Some(inner_sql) = direct_literal {
                    if !mysql_inner_sql_may_set_credentials(inner_sql) {
                        continue;
                    }
                    if depth >= MAX_CRED_RECURSION_DEPTH {
                        budget.mark_exhausted();
                        return true;
                    }
                    if budget.charge_recursive_call().is_none() {
                        return true;
                    }
                    if sql_sets_credentials_with_session_mode_depth(
                        DbEngine::Mysql,
                        inner_sql,
                        SqlSessionMode::mysql(inner_mode),
                        false,
                        depth + 1,
                        budget,
                    ) {
                        return true;
                    }
                    continue;
                }
                if !mysql_expr_may_produce_sql(&toks[rhs_range.clone()], mysql_mode.ansi_quotes) {
                    continue;
                }
                if depth >= MAX_CRED_RECURSION_DEPTH {
                    budget.mark_exhausted();
                    return true;
                }
                match mysql_eval_cred_sql_expr_candidates(
                    &index,
                    rhs_range,
                    MysqlCredEvalOpts {
                        ansi_quotes: mysql_mode.ansi_quotes,
                        allow_unresolved_non_literal_branch: true,
                        strict_concat: false,
                    },
                    0,
                    budget,
                ) {
                    Some(cands) => {
                        for inner_sql in cands {
                            if !mysql_inner_sql_may_set_credentials(&inner_sql) {
                                continue;
                            }
                            if budget.charge_recursive_call().is_none() {
                                return true;
                            }
                            if sql_sets_credentials_with_session_mode_depth(
                                DbEngine::Mysql,
                                &inner_sql,
                                SqlSessionMode::mysql(inner_mode),
                                false,
                                depth + 1,
                                budget,
                            ) {
                                return true;
                            }
                        }
                    }
                    None if budget.is_exhausted() => return true,
                    None => {}
                }
            }
        }
    }

    if engine == DbEngine::Postgres {
        if pg_sets_credential_guc(toks) {
            return true;
        }
        if toks.iter().any(|tok| {
            matches!(tok, CredTok::Word(f) | CredTok::DoubleQuoted(f) if f.eq_ignore_ascii_case("SET_CONFIG"))
        }) {
            let index = CredTokIndex::new(toks);
            if pg_calls_set_config_secret(&index) {
                return true;
            }
        }
    }

    if engine == DbEngine::Sqlite {
        let is_pragma_key = match toks {
            [CredTok::Word(p), key_tok, CredTok::Punct('=' | '('), ..] if p == "PRAGMA" => {
                is_sqlite_key_pragma_name(key_tok)
            }
            [
                CredTok::Word(p),
                _,
                CredTok::Punct('.'),
                key_tok,
                CredTok::Punct('=' | '('),
                ..,
            ] if p == "PRAGMA" => is_sqlite_key_pragma_name(key_tok),
            _ => false,
        };
        if is_pragma_key || sqlite_attach_sets_credentials(toks) {
            return true;
        }
    }

    if matches!(
        toks,
        [CredTok::Word(a), CredTok::Word(b), ..] if a == "SET" && b == "PASSWORD"
    ) && toks[2..]
        .iter()
        .any(|t| is_cred_value_tok(engine, t, allow_placeholder))
    {
        return true;
    }

    if matches!(toks.first(), Some(CredTok::Word(w)) if w == "GRANT")
        && contains_identified_secret(engine, toks, allow_placeholder)
    {
        return true;
    }

    if engine == DbEngine::Postgres
        && matches!(
            toks,
            [CredTok::Word(verb), CredTok::Word(sub), ..]
                if (verb == "CREATE" || verb == "ALTER") && sub == "SUBSCRIPTION"
        )
        && toks[2..].windows(2).any(|win| {
            matches!(&win[0], CredTok::Word(k) if k == "CONNECTION")
                && is_cred_value_tok(engine, &win[1], allow_placeholder)
        })
    {
        return true;
    }

    let role_or_user_body = match toks {
        [CredTok::Word(verb), CredTok::Word(kind), rest @ ..]
            if (verb == "CREATE" || verb == "ALTER")
                && (kind == "ROLE"
                    || kind == "USER"
                    || (engine == DbEngine::Postgres && kind == "GROUP"))
                && !matches!(rest.first(), Some(CredTok::Word(w)) if w == "MAPPING") =>
        {
            Some((kind.as_str(), rest))
        }
        [
            CredTok::Word(a),
            CredTok::Word(b),
            CredTok::Word(c),
            CredTok::Word(kind),
            rest @ ..,
        ] if a == "CREATE"
            && b == "OR"
            && c == "REPLACE"
            && (kind == "ROLE" || kind == "USER")
            && !matches!(rest.first(), Some(CredTok::Word(w)) if w == "MAPPING") =>
        {
            Some((kind.as_str(), rest))
        }
        _ => None,
    };

    if let Some((kind, rest)) = role_or_user_body {
        if contains_password_literal(engine, rest, allow_placeholder)
            || contains_identified_secret(engine, rest, allow_placeholder)
        {
            return true;
        }
        if kind == "USER"
            && rest.windows(2).any(|win| {
                matches!(&win[0], CredTok::Word(w) if w == "REPLACE")
                    && is_cred_value_tok(engine, &win[1], allow_placeholder)
            })
        {
            return true;
        }
    }

    let mapping_or_server_body = match toks {
        [CredTok::Word(verb), CredTok::Word(u), CredTok::Word(m), rest @ ..]
            if (verb == "CREATE" || verb == "ALTER") && u == "USER" && m == "MAPPING" =>
        {
            Some(rest)
        }
        [CredTok::Word(verb), CredTok::Word(s), rest @ ..]
            if (verb == "CREATE" || verb == "ALTER") && s == "SERVER" =>
        {
            Some(rest)
        }
        [
            CredTok::Word(a),
            CredTok::Word(b),
            CredTok::Word(c),
            CredTok::Word(s),
            rest @ ..,
        ] if a == "CREATE" && b == "OR" && c == "REPLACE" && s == "SERVER" => Some(rest),
        _ => None,
    };

    if let Some(rest) = mapping_or_server_body {
        return contains_fdw_secret_option(engine, rest, allow_placeholder);
    }

    if engine == DbEngine::Mysql {
        let repl_body = match toks {
            [
                CredTok::Word(a),
                CredTok::Word(b),
                CredTok::Word(c),
                CredTok::Word(d),
                rest @ ..,
            ] if a == "CHANGE" && b == "REPLICATION" && c == "SOURCE" && d == "TO" => Some(rest),
            [CredTok::Word(a), CredTok::Word(b), rest @ ..] if a == "CHANGE" && b == "MASTER" => {
                Some(rest)
            }
            _ => None,
        };
        if let Some(rest) = repl_body
            && contains_replication_secret_option(engine, rest, allow_placeholder)
        {
            return true;
        }
        if matches!(
            toks,
            [CredTok::Word(a), CredTok::Word(b), ..]
                if a == "START"
                    && (b == "REPLICA" || b == "SLAVE" || b == "GROUP_REPLICATION")
        ) && contains_password_literal(engine, &toks[2..], allow_placeholder)
        {
            return true;
        }
        if matches!(
            toks,
            [CredTok::Word(a), CredTok::Word(b), ..] if a == "CLONE" && b == "INSTANCE"
        ) && contains_identified_secret(engine, &toks[2..], allow_placeholder)
        {
            return true;
        }
    }

    false
}

fn contains_fdw_secret_option(engine: DbEngine, toks: &[CredTok], allow_placeholder: bool) -> bool {
    for idx in 0..toks.len() {
        let (CredTok::Word(w) | CredTok::DoubleQuoted(w)) = &toks[idx] else {
            continue;
        };
        let upper = w.to_ascii_uppercase();
        let is_secret_key = upper == "PASSWORD"
            || upper.ends_with("PASSWORD")
            || upper == "PASSWD"
            || upper == "SECRET"
            || upper.ends_with("_SECRET");
        if !is_secret_key {
            continue;
        }
        if toks
            .get(idx + 1)
            .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
            || (matches!(toks.get(idx + 1), Some(CredTok::Punct('=')))
                && toks
                    .get(idx + 2)
                    .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder)))
        {
            return true;
        }
    }
    false
}

fn contains_replication_secret_option(
    engine: DbEngine,
    toks: &[CredTok],
    allow_placeholder: bool,
) -> bool {
    for idx in 0..toks.len() {
        let CredTok::Word(w) = &toks[idx] else {
            continue;
        };
        if w != "PASSWORD" && !w.ends_with("_PASSWORD") {
            continue;
        }
        if toks
            .get(idx + 1)
            .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder))
            || (matches!(toks.get(idx + 1), Some(CredTok::Punct('=')))
                && toks
                    .get(idx + 2)
                    .is_some_and(|t| is_cred_value_tok(engine, t, allow_placeholder)))
        {
            return true;
        }
    }
    false
}

/// Returns `true` if any SQL statement in `sql` sets a role, user, FDW, or encryption credential.
pub fn sql_sets_credentials(engine: DbEngine, sql: &str) -> bool {
    sql_sets_credentials_with_mysql_mode(engine, sql, None)
}

/// Returns `true` if any SQL statement in `sql` sets a credential using an optional live
/// MySQL [`MysqlQuoteMode`].
pub fn sql_sets_credentials_with_mysql_mode(
    engine: DbEngine,
    sql: &str,
    mysql_mode: Option<MysqlQuoteMode>,
) -> bool {
    sql_sets_credentials_with_session_mode(engine, sql, SqlSessionMode::mysql(mysql_mode))
}

/// Returns `true` if any SQL statement in `sql` sets a credential using live [`SqlSessionMode`]
/// flags and inline PostgreSQL `standard_conforming_strings` tracking.
pub fn sql_sets_credentials_with_session_mode(
    engine: DbEngine,
    sql: &str,
    session_mode: SqlSessionMode,
) -> bool {
    let mut budget = CredEvalBudget::new();
    sql_sets_credentials_with_session_mode_depth(
        engine,
        sql,
        session_mode,
        false,
        0,
        &mut budget,
    )
}

fn sql_sets_credentials_with_session_mode_depth(
    engine: DbEngine,
    sql: &str,
    session_mode: SqlSessionMode,
    allow_placeholder: bool,
    depth: usize,
    budget: &mut CredEvalBudget,
) -> bool {
    let mysql_mode = session_mode.mysql;
    let stmts = split_statements_for_engine_with_session_mode(sql, engine, session_mode.clone());
    let check_all_modes = mysql_mode.is_none() || mysql_stmt_may_touch_sql_mode_text(sql);
    let outer_mode_known = mysql_mode.is_some();
    let check_tokens = |text: &str, pg_scs: bool, budget: &mut CredEvalBudget| {
        let mut has_credentials = |mode: MysqlQuoteMode| {
            if engine != DbEngine::Mysql {
                let toks = tokenize_statement_for_credentials_with_mode(
                    engine,
                    text,
                    mode,
                    MysqlCommentPolicy::UnconditionalOnly,
                    pg_scs,
                );
                return toks.split(|tok| matches!(tok, CredTok::Punct(';'))).any(|sub| {
                    statement_sets_credentials(
                        engine,
                        sub,
                        mode,
                        outer_mode_known,
                        allow_placeholder,
                        depth,
                        budget,
                    )
                });
            }
            let plausible = plausible_mysql_comment_policies(text, mode, mode.server_version);
            if mode.server_version.is_none() && plausible.budget_exhausted {
                return true;
            }
            plausible.policies.into_iter().any(|policy| {
                let effective_mode = policy.apply_to_mode(mode);
                let toks = tokenize_statement_for_credentials_with_mode(
                    engine,
                    text,
                    effective_mode,
                    policy,
                    true,
                );
                toks.split(|tok| matches!(tok, CredTok::Punct(';'))).any(|sub| {
                    statement_sets_credentials(
                        engine,
                        sub,
                        effective_mode,
                        outer_mode_known,
                        allow_placeholder,
                        depth,
                        budget,
                    )
                })
            })
        };
        if engine != DbEngine::Mysql {
            return has_credentials(MysqlQuoteMode::DEFAULT);
        }
        if let Some(mode) = mysql_mode
            && !check_all_modes
        {
            return has_credentials(mode);
        }
        if let Some(mode) = mysql_mode
            && has_credentials(mode)
        {
            return true;
        }
        if has_credentials(MysqlQuoteMode::DEFAULT) {
            return true;
        }
        let has_esc_dq = text.contains("\\\"");
        let has_esc_sq = text.contains("\\'");
        let has_brackets = text.contains('[');
        (has_esc_dq && has_credentials(MysqlQuoteMode::ANSI_QUOTES))
            || (has_esc_sq && has_credentials(MysqlQuoteMode::NO_BACKSLASH_ESCAPES))
            || (has_esc_dq
                && has_esc_sq
                && has_credentials(MysqlQuoteMode::ANSI_AND_NO_BACKSLASH))
            || (has_brackets && has_credentials(MysqlQuoteMode::MSSQL))
            || (has_brackets
                && has_esc_sq
                && has_credentials(MysqlQuoteMode::MSSQL_AND_NO_BACKSLASH))
    };
    let check_with_unicode_trim = |text: &str, pg_scs: bool, budget: &mut CredEvalBudget| {
        check_tokens(text, pg_scs, budget) || {
            let trimmed = text.trim();
            trimmed != text && check_tokens(trimmed, pg_scs, budget)
        }
    };
    if stmts.is_empty() {
        return check_with_unicode_trim(sql, session_mode.pg_standard_conforming_strings(), budget);
    }
    let mut pg_scs = PgScsTracker::from_mode(&session_mode.pg_session_mode());
    for stmt in &stmts {
        let is_cred = if engine == DbEngine::Postgres && pg_scs.active.is_none() {
            check_with_unicode_trim(&stmt.sql, true, budget)
                || check_with_unicode_trim(&stmt.sql, false, budget)
        } else {
            check_with_unicode_trim(&stmt.sql, pg_scs.active.unwrap_or(true), budget)
        };
        if is_cred {
            return true;
        }
        if engine == DbEngine::Postgres {
            pg_scs.apply(&stmt.sql);
        }
    }
    if engine == DbEngine::Postgres && pg_scs.saw_uncertain && sql.contains("\\'") {
        return check_with_unicode_trim(sql, true, budget)
            || check_with_unicode_trim(sql, false, budget);
    }
    engine == DbEngine::Mysql
        && check_all_modes
        && (sql.contains("\\'") || sql.contains("\\\"") || sql.contains('['))
        && check_with_unicode_trim(sql, true, budget)
}

/// Returns `true` if any statement or combined batch text sets credentials while tracking
/// inline MySQL `SET SESSION sql_mode` transitions from `initial_mysql_mode`.
pub fn batch_sets_credentials_with_mysql_mode(
    engine: DbEngine,
    statements: &[String],
    executed_sql_text: &str,
    initial_mysql_mode: Option<MysqlQuoteMode>,
) -> bool {
    batch_sets_credentials_with_session_mode(
        engine,
        statements,
        executed_sql_text,
        SqlSessionMode::mysql(initial_mysql_mode),
    )
}

/// Returns `true` if any statement or combined batch text sets credentials while tracking
/// inline MySQL `SET SESSION sql_mode` and PostgreSQL `standard_conforming_strings` transitions.
pub fn batch_sets_credentials_with_session_mode(
    engine: DbEngine,
    statements: &[String],
    executed_sql_text: &str,
    initial_mode: SqlSessionMode,
) -> bool {
    let mut budget = CredEvalBudget::new();
    let mut active_mysql = initial_mode.mysql;
    let initial_pg = initial_mode.pg_session_mode();
    let mut pg_scs = PgScsTracker::from_mode(&initial_pg);
    let mut saw_mysql_mode_change = false;
    for stmt in statements {
        let is_cred = if engine == DbEngine::Postgres && pg_scs.active.is_none() {
            sql_sets_credentials_with_session_mode_depth(
                engine,
                stmt,
                SqlSessionMode::postgres(true),
                false,
                0,
                &mut budget,
            ) || sql_sets_credentials_with_session_mode_depth(
                engine,
                stmt,
                SqlSessionMode::postgres(false),
                false,
                0,
                &mut budget,
            )
        } else {
            let active_session = SqlSessionMode {
                mysql: active_mysql,
                postgres: (engine == DbEngine::Postgres).then(|| pg_scs.to_session_mode()),
            };
            sql_sets_credentials_with_session_mode_depth(
                engine,
                stmt,
                active_session,
                false,
                0,
                &mut budget,
            )
        };
        if is_cred {
            return true;
        }
        if engine == DbEngine::Mysql
            && let Some(cur) = active_mysql
        {
            match parse_inline_mysql_set_sql_mode(
                stmt,
                cur,
                ConditionalCommentModePolicy::FailClosed,
            ) {
                MysqlSqlModeTransition::Known(next) => {
                    if !next.quote_flags_eq(cur) {
                        saw_mysql_mode_change = true;
                    }
                    active_mysql = Some(next);
                }
                MysqlSqlModeTransition::Unknown => {
                    saw_mysql_mode_change = true;
                    active_mysql = None;
                }
                MysqlSqlModeTransition::Unchanged => {}
            }
        } else if engine == DbEngine::Postgres {
            pg_scs.apply(stmt);
        }
    }
    if trim_sql_whitespace_for_engine(engine, executed_sql_text).is_empty() {
        return false;
    }
    let split_exec = split_statements_for_engine_with_session_mode(
        executed_sql_text,
        engine,
        initial_mode.clone(),
    );
    let stmts_match = !statements.is_empty()
        && split_exec.len() == statements.len()
        && split_exec.iter().zip(statements).all(|(a, b)| a.sql == *b);
    let pg_needs_recheck = engine == DbEngine::Postgres
        && pg_scs.saw_uncertain
        && executed_sql_text.contains("\\'");
    let needs_buffer_recheck = if !stmts_match || pg_needs_recheck {
        true
    } else if engine != DbEngine::Mysql {
        false
    } else if saw_mysql_mode_change || mysql_stmt_may_touch_sql_mode_text(executed_sql_text) {
        true
    } else {
        initial_mode.mysql.is_none()
            && (executed_sql_text.contains("\\'")
                || executed_sql_text.contains("\\\"")
                || executed_sql_text.contains('['))
    };
    if !needs_buffer_recheck {
        return false;
    }
    if pg_needs_recheck {
        let mut budget_on = CredEvalBudget::new();
        let mut budget_off = CredEvalBudget::new();
        return sql_sets_credentials_with_session_mode_depth(
            engine,
            executed_sql_text,
            SqlSessionMode::postgres(true),
            false,
            0,
            &mut budget_on,
        ) || sql_sets_credentials_with_session_mode_depth(
            engine,
            executed_sql_text,
            SqlSessionMode::postgres(false),
            false,
            0,
            &mut budget_off,
        );
    }
    let buffer_mode = SqlSessionMode {
        mysql: if saw_mysql_mode_change || mysql_stmt_may_touch_sql_mode_text(executed_sql_text) {
            None
        } else {
            initial_mode.mysql
        },
        postgres: initial_mode.postgres,
    };
    let mut buffer_budget = CredEvalBudget::new();
    sql_sets_credentials_with_session_mode_depth(
        engine,
        executed_sql_text,
        buffer_mode,
        false,
        0,
        &mut buffer_budget,
    )
}

