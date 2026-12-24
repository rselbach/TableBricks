use super::*;

/// Formats SQL by uppercasing PostgreSQL keywords and breaking major top-level clauses cleanly
/// without altering string literals, quoted identifiers, dollar-quoted bodies, or comments.
pub fn format_sql(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    let mut toks: Vec<FormatTok> = Vec::new();
    let mut i = 0usize;

    while i < len {
        let ch = trimmed[i..].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            let start = i;
            while i < len {
                let c = trimmed[i..].chars().next().unwrap_or('\0');
                if !c.is_whitespace() {
                    break;
                }
                i += c.len_utf8();
            }
            toks.push(FormatTok::Space(trimmed[start..i].to_owned()));
        } else if ch == '\'' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += char_len_at(trimmed, i);
                }
            }
            toks.push(FormatTok::Raw(trimmed[start..i].to_owned()));
        } else if ch == '"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += char_len_at(trimmed, i);
                }
            }
            toks.push(FormatTok::Raw(trimmed[start..i].to_owned()));
        } else if ch == '`' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'`' {
                    if i + 1 < len && bytes[i + 1] == b'`' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += char_len_at(trimmed, i);
                }
            }
            toks.push(FormatTok::Raw(trimmed[start..i].to_owned()));
        } else if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += char_len_at(trimmed, i);
            }
            toks.push(FormatTok::Raw(trimmed[start..i].to_owned()));
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let start = i;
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
                    i += char_len_at(trimmed, i);
                }
            }
            toks.push(FormatTok::Raw(trimmed[start..i].to_owned()));
        } else if ch == '$'
            && let Some(tag) = parse_dollar_tag(&trimmed[i..])
        {
            let start = i;
            i += tag.len();
            while i < len {
                if bytes[i] == b'$' && trimmed[i..].starts_with(tag) {
                    i += tag.len();
                    break;
                }
                i += char_len_at(trimmed, i);
            }
            toks.push(FormatTok::Raw(trimmed[start..i].to_owned()));
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            let start = i;
            while i < len {
                let c = trimmed[i..].chars().next().unwrap_or('\0');
                if !(c.is_ascii_alphanumeric() || c == '_') {
                    break;
                }
                i += c.len_utf8();
            }
            let word = &trimmed[start..i];
            if is_sql_keyword(word) {
                toks.push(FormatTok::Word(word.to_ascii_uppercase()));
            } else {
                toks.push(FormatTok::Raw(word.to_owned()));
            }
        } else {
            i += ch.len_utf8();
            toks.push(FormatTok::Punct(ch));
        }
    }

    let mut out = String::with_capacity(trimmed.len() + 32);
    let mut paren_depth = 0usize;
    let mut at_line_start = true;
    let mut pending_space = false;

    let mut idx = 0usize;
    while idx < toks.len() {
        match &toks[idx] {
            FormatTok::Space(ws) => {
                if ws.contains('\n') {
                    if !at_line_start {
                        out.push('\n');
                        at_line_start = true;
                    }
                    pending_space = false;
                } else if !at_line_start {
                    pending_space = true;
                }
                idx += 1;
            }
            FormatTok::Punct(ch) => {
                let c = *ch;
                if c == '(' {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    out.push('(');
                    paren_depth += 1;
                    at_line_start = false;
                } else if c == ')' {
                    paren_depth = paren_depth.saturating_sub(1);
                    pending_space = false;
                    out.push(')');
                    at_line_start = false;
                } else if c == ';' {
                    pending_space = false;
                    out.push(';');
                    let has_more = toks[idx + 1..].iter().any(|t| !matches!(t, FormatTok::Space(_)));
                    if has_more {
                        out.push('\n');
                        at_line_start = true;
                    } else {
                        at_line_start = false;
                    }
                } else if c == ',' || c == '.' {
                    pending_space = c == ',';
                    out.push(c);
                    at_line_start = false;
                } else {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    out.push(c);
                    at_line_start = false;
                }
                idx += 1;
            }
            FormatTok::Word(kw) => {
                let next_word = next_non_space_word(&toks, idx + 1);
                let prev_non_space_was_join_mod = prev_non_space_word(&toks, idx)
                    .is_some_and(|w| matches!(w, "LEFT" | "RIGHT" | "FULL" | "INNER" | "CROSS" | "OUTER"));
                let is_clause_start = paren_depth == 0
                    && match kw.as_str() {
                        "SELECT" if idx > 0 => true,
                        "FROM" | "WHERE" | "HAVING" | "LIMIT" | "OFFSET" | "RETURNING" | "UNION" | "VALUES"
                        | "SET" => true,
                        "GROUP" | "ORDER" if next_word == Some("BY") => true,
                        "LEFT" | "RIGHT" | "INNER" | "CROSS" | "FULL" if next_word == Some("JOIN") || next_word == Some("OUTER") => true,
                        "JOIN" if !prev_non_space_was_join_mod => true,
                        _ => false,
                    };

                if is_clause_start && !at_line_start {
                    out.push('\n');
                    pending_space = false;
                } else if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push_str(kw);
                at_line_start = false;
                idx += 1;
            }
            FormatTok::Raw(raw) => {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push_str(raw);
                at_line_start = false;
                idx += 1;
            }
        }
    }

    return_clean_formatted(out)
}

fn return_clean_formatted(mut out: String) -> String {
    while out.ends_with('\n') || out.ends_with(' ') {
        out.pop();
    }
    out
}

fn next_non_space_word(toks: &[impl WordInspect], from: usize) -> Option<&str> {
    toks[from..]
        .iter()
        .find(|t| !t.is_space())
        .and_then(|t| t.word_str())
}

fn prev_non_space_word(toks: &[impl WordInspect], before: usize) -> Option<&str> {
    toks[..before]
        .iter()
        .rev()
        .find(|t| !t.is_space())
        .and_then(|t| t.word_str())
}

trait WordInspect {
    fn is_space(&self) -> bool;
    fn word_str(&self) -> Option<&str>;
}

#[derive(Clone, Debug)]
enum FormatTok {
    Space(String),
    Word(String),
    Punct(char),
    Raw(String),
}

impl WordInspect for FormatTok {
    fn is_space(&self) -> bool {
        matches!(self, Self::Space(_))
    }

    fn word_str(&self) -> Option<&str> {
        match self {
            Self::Word(w) => Some(w.as_str()),
            _ => None,
        }
    }
}

fn is_sql_keyword(word: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "ALL", "ALTER", "ANALYZE", "AND", "AS", "ASC", "ATTACH", "BEGIN", "BETWEEN", "BY", "CASE", "CAST",
        "COALESCE", "COMMIT", "CONFLICT", "CONSTRAINT", "CREATE", "CROSS", "DEFAULT", "DELETE", "DESC",
        "DESCRIBE", "DETACH", "DISTINCT", "DO", "DROP", "ELSE", "END", "EXCEPT", "EXISTS", "EXPLAIN", "FALSE",
        "FETCH", "FIRST", "FOREIGN", "FROM", "FULL", "GROUP", "HAVING", "ILIKE", "IN", "INDEX", "INNER",
        "INSERT", "INTERSECT", "INTO", "IS", "JOIN", "KEY", "LAST", "LEFT", "LIKE", "LIMIT", "MATERIALIZED",
        "NOT", "NULL", "NULLS", "OFFSET", "ON", "ONLY", "OR", "ORDER", "OUTER", "OVER", "PARTITION", "PRAGMA",
        "PRIMARY", "REFERENCES", "REPLACE", "RETURNING", "RIGHT", "ROLLBACK", "SELECT", "SET", "SHOW", "TABLE",
        "THEN", "TRUE", "UNION", "UNIQUE", "UPDATE", "USE", "USING", "VALUES", "VIEW", "WHEN", "WHERE", "WITH",
    ];
    KEYWORDS.iter().any(|kw| kw.eq_ignore_ascii_case(word))
}

