//! SQL source — schema, migrations, and routines — indexed as code.
//!
//! `.sql` is also the extension of a data dump, so it is not a tree-sitter
//! registry row: claiming the extension would run before the dump sniff and
//! steal `INSERT`/`COPY` files (#295, #2337). Symbols are the names on
//! `CREATE` statements. A file the row parser does not read (Postgres
//! `COPY … FROM stdin`, or an `INSERT` the dump lexer skips) falls through
//! here from [`super::sqldump`]; schema in that file is still indexed, and a
//! file with no schema is refused with [`DATA_ONLY_DUMP_REASON`] — unless it
//! is a seed migration (#2877): `INSERT`-only and small, or a migration/seed
//! path up to [`BODY_CAP`], with no `COPY … FROM stdin` block. Those are
//! indexed as one SQL code document so their text stays searchable.

use super::{ExtractStats, FieldOrigin, RawRecord, Sink};
use crate::sniff::{sql_dump_has_rows, SqlLex};
use anyhow::Result;
use serde_json::{Map, Value};
use std::io::Read;
use std::path::Path;

/// Stored file body. Past this, row data is not kept and the body is the
/// DDL text only — a multi-gigabyte `COPY` must not become one document.
const BODY_CAP: usize = 2 << 20;
/// One statement is buffered only up to here. A bulk `INSERT` is classified
/// from its head and the rest is discarded.
const STMT_CAP: usize = 64 << 10;
const CODE_CHARS: usize = 400;
const IMPL_CAP: usize = 16 << 10;
/// Cap per-table extracted columns so very wide tables cannot explode doc count.
const MAX_COLUMNS_PER_TABLE: usize = 200;
/// Cap CTEs extracted from a single statement.
const MAX_CTES_PER_STMT: usize = 200;
/// Cap `ALTER TABLE` actions scanned in a single statement.
const MAX_ALTER_ACTIONS_PER_STMT: usize = 200;
/// #2877: an `INSERT`-only `.sql` file at or under this size is a seed
/// migration (default settings, lookup rows), not a dump, wherever it lives.
const SEED_MAX_BYTES: u64 = 256 << 10;
/// #2877: under a migration / seed path or name, the seed allowance runs up
/// to the stored-body cap. Past it the body would be DDL-only (empty here),
/// so a bigger file is a dump by construction.
const MIGRATION_SEED_MAX_BYTES: u64 = BODY_CAP as u64;

/// `scan_file` prints this instead of "no records extracted" when a `.sql`
/// file is row data and nothing in it is schema.
pub const DATA_ONLY_DUMP_REASON: &str = "SQL data-only dump: no schema statements to index; COPY ... FROM stdin row data is skipped, and INSERT rows are indexed only when the statement parses";

struct SqlSym {
    name: String,
    kind: &'static str,
    line: usize,
    end_line: usize,
    code: String,
    impl_text: String,
}

enum Phase {
    Sql,
    Copy { at_bol: bool, idx: usize },
}

struct ScanOut {
    symbols: Vec<SqlSym>,
    /// `(table_name, column_name)` pairs discovered in `CREATE TABLE` and
    /// `ALTER TABLE ... ADD [COLUMN]`, used to populate both qualified and
    /// bare column names in `defs` and `columns`.
    columns: Vec<(String, String)>,
    saw_row_data: bool,
    /// A `COPY … FROM stdin` block was seen: bulk row data, never a seed.
    saw_copy: bool,
    /// Decoded bytes read.
    bytes: u64,
    /// Full decoded text when the file fits in [`BODY_CAP`], otherwise the
    /// DDL statements only.
    body: String,
}

pub fn extract(path: &Path, logical: &Path, gzip: bool, sink: Sink) -> Result<ExtractStats> {
    let reader = super::open_reader(path, gzip, None)?;
    let scan = scan_sql(reader)?;
    if scan.symbols.is_empty()
        && scan.saw_row_data
        && !keeps_data_only_file(logical, scan.bytes, scan.saw_copy)
    {
        return Ok(ExtractStats::default());
    }
    if scan.body.trim().is_empty() && scan.symbols.is_empty() {
        return Ok(ExtractStats::default());
    }
    Ok(emit(logical, &scan, sink))
}

/// #2877: whether a schema-less `.sql` file of row statements is a seed
/// migration to index as source rather than a data dump to skip.
fn keeps_data_only_file(logical: &Path, bytes: u64, saw_copy: bool) -> bool {
    if saw_copy || bytes > MIGRATION_SEED_MAX_BYTES {
        return false;
    }
    bytes <= SEED_MAX_BYTES || is_migration_path(logical)
}

/// A path that names a migration or seed file: a directory such as
/// `migrations/`, `db/migrate/`, `seeds/`, `seeders/`, `fixtures/`, a file
/// name with `seed`/`migration` in it, a Flyway name (`V3__x.sql`,
/// `R__x.sql`), or a numbered / timestamped name (`0003_x.sql`,
/// `20240101120000_x.sql`).
fn is_migration_path(logical: &Path) -> bool {
    let dir_hit = logical
        .parent()
        .into_iter()
        .flat_map(|p| p.components())
        .filter_map(|c| c.as_os_str().to_str())
        .map(|c| c.to_ascii_lowercase())
        .any(|c| {
            c.contains("migrat")
                || c.contains("seed")
                || c == "fixtures"
                || c == "changelog"
                || c == "changelogs"
        });
    if dir_hit {
        return true;
    }
    let Some(name) = logical.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.contains("seed") || lower.contains("migrat") {
        return true;
    }
    let b = lower.as_bytes();
    // Flyway versioned / repeatable: `V<digits…>__name`, `R__name`.
    if let Some(rest) = lower.strip_prefix('v') {
        let digits = rest
            .bytes()
            .take_while(|c| c.is_ascii_digit() || *c == b'.' || *c == b'_')
            .count();
        if digits > 0 && rest[..digits].bytes().any(|c| c.is_ascii_digit()) && rest.contains("__") {
            return true;
        }
    }
    if lower.starts_with("r__") {
        return true;
    }
    // Numbered / timestamped: at least three leading digits, then `_`/`-`.
    let lead = b.iter().take_while(|c| c.is_ascii_digit()).count();
    lead >= 3 && matches!(b.get(lead), Some(b'_') | Some(b'-'))
}

fn scan_sql(mut reader: impl Read) -> Result<ScanOut> {
    let mut lex = SqlLex::default();
    let mut phase = Phase::Sql;
    let mut full: Vec<u8> = Vec::new();
    let mut keep_full = true;
    let mut stmt: Vec<u8> = Vec::new();
    let mut keep_stmt = true;
    let mut line: usize = 1;
    let mut stmt_line: usize = 1;
    let mut stmt_end_line: usize = 1;
    let mut symbols = Vec::new();
    let mut columns = Vec::new();
    let mut saw_row_data = false;
    let mut saw_copy = false;
    let mut bytes: u64 = 0;
    let mut ddl = String::new();
    let mut buf = [0u8; 64 << 10];

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        for &b in &buf[..n] {
            if keep_full {
                if full.len() >= BODY_CAP {
                    keep_full = false;
                    full.clear();
                } else {
                    full.push(b);
                }
            }
            if let Phase::Copy { at_bol, idx } = &mut phase {
                if b == b'\n' {
                    line += 1;
                }
                if copy_terminator(b, at_bol, idx) {
                    phase = Phase::Sql;
                }
                continue;
            }

            if stmt.is_empty() && b.is_ascii_whitespace() {
                if b == b'\n' {
                    line += 1;
                }
                let mut ignored = [0u8; 2];
                let _ = lex.feed(b, &mut ignored);
                continue;
            }
            if stmt.is_empty() {
                stmt_line = line;
                stmt_end_line = line;
                keep_stmt = true;
            }
            if keep_stmt {
                if stmt.len() >= STMT_CAP {
                    keep_stmt = false;
                } else {
                    stmt.push(b);
                }
            }
            if b == b'\n' {
                line += 1;
            } else {
                stmt_end_line = line;
            }
            let mut visible = [0u8; 2];
            let step = lex.feed(b, &mut visible);
            if step.end_stmt {
                if take_statement(
                    &stmt,
                    stmt_line,
                    stmt_end_line,
                    &mut symbols,
                    &mut columns,
                    &mut saw_row_data,
                    &mut ddl,
                ) {
                    saw_copy = true;
                    phase = Phase::Copy {
                        at_bol: true,
                        idx: 0,
                    };
                }
                stmt.clear();
                keep_stmt = true;
            }
        }
    }
    if !stmt.is_empty()
        && take_statement(
            &stmt,
            stmt_line,
            stmt_end_line,
            &mut symbols,
            &mut columns,
            &mut saw_row_data,
            &mut ddl,
        )
    {
        saw_copy = true;
    }
    // A `\.` with no trailing newline is still the end of COPY data.
    let body = if keep_full {
        String::from_utf8_lossy(&full).into_owned()
    } else {
        ddl
    };
    Ok(ScanOut {
        symbols,
        columns,
        saw_row_data,
        saw_copy,
        bytes,
        body,
    })
}

/// `true` when the statement is `COPY … FROM stdin` and the following bytes
/// are row data, not SQL.
fn take_statement(
    stmt: &[u8],
    line: usize,
    end_line: usize,
    symbols: &mut Vec<SqlSym>,
    columns: &mut Vec<(String, String)>,
    saw_row_data: &mut bool,
    ddl: &mut String,
) -> bool {
    let text = String::from_utf8_lossy(stmt);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let base_line = line_of(&text, trimmed, line);
    let head = trim_sql_noise(trimmed);
    if head.is_empty() {
        return false;
    }
    let copy = is_copy_stdin(head);
    if copy {
        *saw_row_data = true;
        return true;
    }
    let has_named_query = extract_named_queries(trimmed, base_line, end_line, symbols);
    let insert = is_insert_values(head);
    if insert && !has_named_query {
        *saw_row_data = true;
        return false;
    }
    if let Some((kind, name, after_name)) = match_create(head) {
        let create_line = line_of(trimmed, head, base_line);
        let code = cap_chars(trimmed, CODE_CHARS);
        let impl_text = cap_bytes(trimmed, IMPL_CAP);
        symbols.push(SqlSym {
            name: name.clone(),
            kind,
            line: create_line,
            end_line: end_line.max(create_line),
            code,
            impl_text,
        });
        if kind == "table" {
            if trim_sql_noise(after_name).starts_with('(') {
                extract_create_table_members(
                    trimmed, base_line, &name, after_name, symbols, columns,
                );
            } else {
                extract_view_ctes(trimmed, base_line, after_name, symbols);
            }
        } else if kind == "view" {
            extract_view_ctes(trimmed, base_line, after_name, symbols);
        }
    } else if extract_alter_table(trimmed, base_line, end_line, head, symbols, columns) {
        // ALTER TABLE symbol + added columns/constraints already recorded.
    } else {
        extract_ctes(trimmed, base_line, head, symbols);
    }
    if has_named_query || is_source_stmt(head) {
        append_ddl(ddl, trimmed);
    }
    false
}

fn is_copy_stdin(head: &str) -> bool {
    starts_with_kw(head, "copy") && sql_dump_has_rows(head.as_bytes())
}

fn is_insert_values(head: &str) -> bool {
    starts_with_kw(head, "insert") && sql_dump_has_rows(head.as_bytes())
}

fn is_source_stmt(head: &str) -> bool {
    let head = skip_leading_jinja(head);
    let Some(word) = first_word(head) else {
        return false;
    };
    matches!(
        word.to_ascii_lowercase().as_str(),
        "create"
            | "alter"
            | "drop"
            | "grant"
            | "revoke"
            | "comment"
            | "do"
            | "select"
            | "with"
            | "update"
            | "delete"
            | "merge"
            | "truncate"
            | "refresh"
            | "call"
    )
}

fn first_word(s: &str) -> Option<&str> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    if end == 0 {
        None
    } else {
        Some(&s[..end])
    }
}

/// `true` when `b` finishes a `\.` terminator line.
fn copy_terminator(b: u8, at_bol: &mut bool, idx: &mut usize) -> bool {
    const END: &[u8] = b"\\.";
    if *at_bol {
        if *idx < END.len() && b == END[*idx] {
            *idx += 1;
            return false;
        }
        if *idx == END.len() && (b == b'\n' || b == b'\r') {
            *idx = 0;
            *at_bol = true;
            return true;
        }
        *idx = 0;
        if b == b'\n' {
            return false;
        }
        *at_bol = false;
        return false;
    }
    if b == b'\n' {
        *at_bol = true;
        *idx = 0;
    }
    false
}

fn append_ddl(ddl: &mut String, stmt: &str) {
    if ddl.len() >= BODY_CAP {
        return;
    }
    if !ddl.is_empty() {
        ddl.push('\n');
    }
    let room = BODY_CAP.saturating_sub(ddl.len());
    if stmt.len() <= room {
        ddl.push_str(stmt);
    } else {
        let mut cut = room;
        while cut > 0 && !stmt.is_char_boundary(cut) {
            cut -= 1;
        }
        ddl.push_str(&stmt[..cut]);
    }
}

fn trim_sql_noise(s: &str) -> &str {
    let mut s = s.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            if let Some(i) = rest.find('\n') {
                s = rest[i + 1..].trim_start();
                continue;
            }
            return "";
        }
        if let Some(rest) = s.strip_prefix("/*") {
            if let Some(i) = rest.find("*/") {
                s = rest[i + 2..].trim_start();
                continue;
            }
            return "";
        }
        return s;
    }
}

fn offset_in(base: &str, sub: &str) -> usize {
    let base_ptr = base.as_ptr() as usize;
    let sub_ptr = sub.as_ptr() as usize;
    debug_assert!(sub_ptr >= base_ptr && sub_ptr <= base_ptr + base.len());
    sub_ptr.saturating_sub(base_ptr).min(base.len())
}

fn line_of(base: &str, sub: &str, base_line: usize) -> usize {
    let off = offset_in(base, sub);
    base_line
        + base.as_bytes()[..off]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
}

fn end_line_of(base: &str, sub: &str, base_line: usize) -> usize {
    let trimmed = sub.trim_end();
    if trimmed.is_empty() {
        return line_of(base, sub, base_line);
    }
    let start = offset_in(base, trimmed);
    let end = (start + trimmed.len()).min(base.len());
    base_line
        + base.as_bytes()[..end]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
}

/// Skip leading SQL comments, whitespace, and dbt/Jinja blocks (`{{ ... }}`,
/// `{% ... %}`, `{# ... #}`) so analytics/dbt models starting with
/// `{{ config(...) }}` still classify and extract CTEs cleanly.
fn skip_leading_jinja(mut s: &str) -> &str {
    loop {
        s = trim_sql_noise(s);
        let close = if let Some(rest) = s.strip_prefix("{{") {
            rest.find("}}").map(|i| 2 + i + 2)
        } else if let Some(rest) = s.strip_prefix("{%") {
            rest.find("%}").map(|i| 2 + i + 2)
        } else if let Some(rest) = s.strip_prefix("{#") {
            rest.find("#}").map(|i| 2 + i + 2)
        } else {
            None
        };
        if let Some(advance) = close {
            s = &s[advance..];
            continue;
        }
        return s;
    }
}

fn starts_with_kw(s: &str, kw: &str) -> bool {
    let s = trim_sql_noise(s);
    // `get` also rejects a prefix that ends inside a character, so a head
    // opening with CJK text is simply not the ASCII keyword (#2547).
    let Some(head) = s.get(..kw.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(kw) {
        return false;
    }
    s.as_bytes()
        .get(kw.len())
        .is_none_or(|b| !is_ident_byte(*b))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

struct Words<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> Words<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s: trim_sql_noise(s),
            i: 0,
        }
    }

    fn skip_ws(&mut self) {
        let rest = &self.s[self.i..];
        let cleaned = trim_sql_noise(rest);
        self.i += rest.len() - cleaned.len();
    }

    fn eat(&mut self, kw: &str) -> bool {
        self.skip_ws();
        let rest = &self.s[self.i..];
        // Boundary-checked for the same reason as `starts_with_kw` (#2547).
        let Some(head) = rest.get(..kw.len()) else {
            return false;
        };
        if head.eq_ignore_ascii_case(kw)
            && rest
                .as_bytes()
                .get(kw.len())
                .is_none_or(|b| !is_ident_byte(*b))
        {
            self.i += kw.len();
            true
        } else {
            false
        }
    }

    fn rest(&mut self) -> &'a str {
        self.skip_ws();
        &self.s[self.i..]
    }

    fn advance_to(&mut self, tail: &'a str) {
        self.i = offset_in(self.s, tail);
    }
}

fn match_create(stmt: &str) -> Option<(&'static str, String, &str)> {
    let mut w = Words::new(stmt);
    if !w.eat("create") {
        return None;
    }
    loop {
        if w.eat("or") {
            if !w.eat("replace") {
                return None;
            }
            continue;
        }
        if w.eat("temp")
            || w.eat("temporary")
            || w.eat("unlogged")
            || w.eat("unique")
            || w.eat("materialized")
            || w.eat("constraint")
            || w.eat("global")
            || w.eat("local")
            || w.eat("foreign")
            || w.eat("recursive")
            || w.eat("fulltext")
            || w.eat("spatial")
            || w.eat("clustered")
            || w.eat("nonclustered")
        {
            continue;
        }
        break;
    }
    let kind = if w.eat("table") {
        "table"
    } else if w.eat("view") {
        "view"
    } else if w.eat("function") {
        "function"
    } else if w.eat("procedure") {
        "procedure"
    } else if w.eat("index") {
        "index"
    } else if w.eat("trigger") {
        "trigger"
    } else if w.eat("type") {
        "type"
    } else if w.eat("domain") {
        "domain"
    } else if w.eat("schema") {
        "schema"
    } else if w.eat("sequence") {
        "sequence"
    } else if w.eat("policy") {
        "policy"
    } else if w.eat("extension") {
        "extension"
    } else {
        return None;
    };
    loop {
        if w.eat("concurrently") {
            continue;
        }
        if w.eat("if") {
            let _ = w.eat("not");
            let _ = w.eat("exists");
            continue;
        }
        break;
    }
    if kind == "schema" {
        let _ = w.eat("authorization");
    }
    let name_pos = w.rest();
    // Anonymous Postgres index: `CREATE INDEX ON tbl (col)` has no index name.
    if kind == "index" && starts_with_unquoted_kw(name_pos, "on") {
        return None;
    }
    let (name, after_name) = parse_qualified_name_rest(name_pos)?;
    if name.is_empty() || name.chars().count() > 200 {
        return None;
    }
    Some((kind, name, after_name))
}

fn parse_qualified_name_rest(s: &str) -> Option<(String, &str)> {
    let mut rest = trim_sql_noise(s);
    let (name, next) = parse_ident(rest)?;
    if name.is_empty() {
        return None;
    }
    let mut last = name;
    rest = trim_sql_noise(next);
    while let Some(r) = rest.strip_prefix('.') {
        rest = trim_sql_noise(r);
        let (name, next) = parse_ident(rest)?;
        if name.is_empty() {
            return None;
        }
        last = name;
        rest = trim_sql_noise(next);
    }
    Some((last, rest))
}

fn starts_with_unquoted_kw(s: &str, kw: &str) -> bool {
    let s = trim_sql_noise(s);
    if matches!(s.as_bytes().first(), Some(b'"' | b'`' | b'[')) {
        return false;
    }
    starts_with_kw(s, kw)
}

/// If `bytes[i..]` starts a Postgres dollar-quote tag (`$$` or `$tag$`),
/// return the tag slice (including both `$` delimiters).
fn match_dollar_tag(bytes: &[u8], i: usize) -> Option<&[u8]> {
    if bytes.get(i) != Some(&b'$') {
        return None;
    }
    let mut j = i + 1;
    if j < bytes.len() && bytes[j] == b'$' {
        return Some(&bytes[i..=j]);
    }
    if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
        j += 1;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'$' {
            return Some(&bytes[i..=j]);
        }
    }
    None
}

/// Advance past a SQL comment, quoted literal/identifier, or dollar-quoted
/// body if one starts at `bytes[i]`. Returns `Some(next_index)` when consumed.
fn skip_sql_atom(bytes: &[u8], i: usize) -> Option<usize> {
    let b = *bytes.get(i)?;
    match b {
        b'-' if bytes.get(i + 1) == Some(&b'-') => {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        b'/' if bytes.get(i + 1) == Some(&b'*') => {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j + 1 < bytes.len() && depth > 0 {
                if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            Some(if depth == 0 { j } else { bytes.len() })
        }
        b'\'' | b'"' | b'`' => {
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b {
                    if bytes.get(j + 1) == Some(&b) {
                        j += 2;
                        continue;
                    }
                    return Some(j + 1);
                }
                j += 1;
            }
            Some(bytes.len())
        }
        b'$' => {
            let tag = match_dollar_tag(bytes, i)?;
            let mut j = i + tag.len();
            while j + tag.len() <= bytes.len() {
                if &bytes[j..j + tag.len()] == tag {
                    return Some(j + tag.len());
                }
                j += 1;
            }
            Some(bytes.len())
        }
        _ => None,
    }
}

/// Given `s` starting with `(`, return `(inside, rest_after_close)`. If the
/// closing `)` was truncated by [`STMT_CAP`], returns everything after `(`.
fn skip_balanced_paren(s: &str) -> Option<(&str, &str)> {
    if !s.starts_with('(') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 1usize;
    let mut depth = 1usize;
    while i < bytes.len() {
        if let Some(next) = skip_sql_atom(bytes, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&s[1..i], &s[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some((&s[1..], &s[s.len()..]))
}

/// Split `s` on commas at parenthesis depth 0, ignoring commas inside SQL
/// strings, quoted identifiers, dollar-quoted blocks, and comments.
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        if let Some(next) = skip_sql_atom(bytes, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

fn is_table_clause_kw(s: &str) -> bool {
    const TABLE_CLAUSE_KWS: &[&str] = &[
        "primary",
        "foreign",
        "unique",
        "check",
        "exclude",
        "index",
        "key",
        "fulltext",
        "spatial",
        "like",
        "period",
        "constraint",
        "generated",
        "with",
        "select",
        "values",
        "cluster",
        "distributed",
        "partition",
    ];
    TABLE_CLAUSE_KWS
        .iter()
        .any(|kw| starts_with_unquoted_kw(s, kw))
}

fn is_alter_add_non_column_kw(s: &str) -> bool {
    const NON_COL_KWS: &[&str] = &[
        "constraint",
        "primary",
        "foreign",
        "unique",
        "check",
        "exclude",
        "index",
        "key",
        "fulltext",
        "spatial",
        "partition",
        "period",
        "generated",
        "supplemental",
    ];
    NON_COL_KWS.iter().any(|kw| starts_with_unquoted_kw(s, kw))
}

fn extract_create_table_members(
    full_text: &str,
    base_line: usize,
    table_name: &str,
    after_name: &str,
    symbols: &mut Vec<SqlSym>,
    columns: &mut Vec<(String, String)>,
) {
    let rest = trim_sql_noise(after_name);
    let Some((inside, _)) = skip_balanced_paren(rest) else {
        return;
    };
    let mut col_count = 0usize;
    for raw_item in split_top_level_commas(inside) {
        let item = trim_sql_noise(raw_item).trim_end();
        if item.is_empty() {
            continue;
        }
        let item_line = line_of(full_text, item, base_line);
        let item_end_line = end_line_of(full_text, item, base_line).max(item_line);
        if starts_with_unquoted_kw(item, "constraint") {
            let mut cw = Words::new(item);
            let _ = cw.eat("constraint");
            if let Some((cname, _)) = parse_ident(cw.rest()) {
                if !cname.is_empty() && cname.chars().count() <= 200 {
                    symbols.push(SqlSym {
                        name: cname,
                        kind: "constraint",
                        line: item_line,
                        end_line: item_end_line,
                        code: cap_chars(item, CODE_CHARS),
                        impl_text: cap_bytes(item, IMPL_CAP),
                    });
                }
            }
            continue;
        }
        if is_table_clause_kw(item) {
            continue;
        }
        if col_count >= MAX_COLUMNS_PER_TABLE {
            continue;
        }
        let Some((col, _)) = parse_ident(item) else {
            continue;
        };
        if col.is_empty() || col.chars().count() > 200 {
            continue;
        }
        col_count += 1;
        columns.push((table_name.to_string(), col.clone()));
        symbols.push(SqlSym {
            name: format!("{table_name}.{col}"),
            kind: "column",
            line: item_line,
            end_line: item_end_line,
            code: cap_chars(item, CODE_CHARS),
            impl_text: cap_bytes(item, IMPL_CAP),
        });
    }
}

fn extract_alter_table(
    full_text: &str,
    base_line: usize,
    stmt_end_line: usize,
    head: &str,
    symbols: &mut Vec<SqlSym>,
    columns: &mut Vec<(String, String)>,
) -> bool {
    let mut w = Words::new(head);
    if !w.eat("alter") || !w.eat("table") {
        return false;
    }
    loop {
        if w.eat("if") {
            let _ = w.eat("exists");
            continue;
        }
        if w.eat("only") {
            continue;
        }
        break;
    }
    let Some((table_name, after_name)) = parse_qualified_name_rest(w.rest()) else {
        return false;
    };
    if table_name.is_empty() || table_name.chars().count() > 200 {
        return false;
    }
    let alter_line = line_of(full_text, head, base_line);
    let trimmed_head = head.trim_end();
    symbols.push(SqlSym {
        name: table_name.clone(),
        kind: "alter_table",
        line: alter_line,
        end_line: stmt_end_line.max(alter_line),
        code: cap_chars(trimmed_head, CODE_CHARS),
        impl_text: cap_bytes(trimmed_head, IMPL_CAP),
    });

    for raw_act in split_top_level_commas(after_name)
        .into_iter()
        .take(MAX_ALTER_ACTIONS_PER_STMT)
    {
        let act = trim_sql_noise(raw_act).trim_end();
        if act.is_empty() {
            continue;
        }
        let mut aw = Words::new(act);
        if !aw.eat("add") {
            continue;
        }
        let act_line = line_of(full_text, act, base_line);
        let act_end_line = end_line_of(full_text, act, base_line).max(act_line);
        if aw.eat("constraint") {
            if aw.eat("if") {
                let _ = aw.eat("not");
                let _ = aw.eat("exists");
            }
            if let Some((cname, _)) = parse_ident(aw.rest()) {
                if !cname.is_empty() && cname.chars().count() <= 200 {
                    symbols.push(SqlSym {
                        name: cname,
                        kind: "constraint",
                        line: act_line,
                        end_line: act_end_line,
                        code: cap_chars(act, CODE_CHARS),
                        impl_text: cap_bytes(act, IMPL_CAP),
                    });
                }
            }
            continue;
        }
        let explicit_col = aw.eat("column");
        if aw.eat("if") {
            let _ = aw.eat("not");
            let _ = aw.eat("exists");
        }
        let col_rest = aw.rest();
        if col_rest.starts_with('(') {
            extract_create_table_members(
                full_text,
                base_line,
                &table_name,
                col_rest,
                symbols,
                columns,
            );
            continue;
        }
        if !explicit_col && is_alter_add_non_column_kw(col_rest) {
            continue;
        }
        let Some((col, tail)) = parse_ident(col_rest) else {
            continue;
        };
        if !explicit_col {
            let tail = trim_sql_noise(tail);
            if tail.is_empty() || tail.starts_with('(') {
                continue;
            }
        }
        if col.is_empty() || col.chars().count() > 200 {
            continue;
        }
        columns.push((table_name.clone(), col.clone()));
        symbols.push(SqlSym {
            name: format!("{table_name}.{col}"),
            kind: "column",
            line: act_line,
            end_line: act_end_line,
            code: cap_chars(act, CODE_CHARS),
            impl_text: cap_bytes(act, IMPL_CAP),
        });
    }
    true
}

fn extract_view_ctes(
    full_text: &str,
    base_line: usize,
    after_name: &str,
    symbols: &mut Vec<SqlSym>,
) {
    let mut w = Words::new(after_name);
    // Optional view column list: `CREATE VIEW v (a, b) AS ...`
    if w.rest().starts_with('(') {
        if let Some((_, after)) = skip_balanced_paren(w.rest()) {
            w.advance_to(after);
        }
    }
    // Optional `WITH (security_barrier = true)` storage parameters before `AS`.
    if w.eat("with") && w.rest().starts_with('(') {
        if let Some((_, after)) = skip_balanced_paren(w.rest()) {
            w.advance_to(after);
        }
    }
    if w.eat("as") {
        extract_ctes(full_text, base_line, w.rest(), symbols);
    }
}

fn extract_ctes(full_text: &str, base_line: usize, slice: &str, symbols: &mut Vec<SqlSym>) {
    let start = skip_leading_jinja(slice);
    let mut w = Words::new(start);
    if !w.eat("with") {
        return;
    }
    let _ = w.eat("recursive");
    for _ in 0..MAX_CTES_PER_STMT {
        let cte_start = w.rest();
        let Some((cte_name, after_name)) = parse_ident(cte_start) else {
            break;
        };
        if cte_name.is_empty() || cte_name.chars().count() > 200 {
            break;
        }
        w.advance_to(after_name);
        // Optional column list: `cte_name (col1, col2) AS (...)`
        if w.rest().starts_with('(') {
            let Some((_, after_cols)) = skip_balanced_paren(w.rest()) else {
                break;
            };
            w.advance_to(after_cols);
        }
        if !w.eat("as") {
            break;
        }
        let _ = w.eat("not");
        let _ = w.eat("materialized");
        let body_start = w.rest();
        let Some((_, after_body)) = skip_balanced_paren(body_start) else {
            break;
        };
        let cte_len = offset_in(cte_start, after_body);
        let cte_slice = cte_start[..cte_len].trim_end();
        let cte_line = line_of(full_text, cte_start, base_line);
        let cte_end = end_line_of(full_text, cte_slice, base_line).max(cte_line);
        symbols.push(SqlSym {
            name: cte_name,
            kind: "cte",
            line: cte_line,
            end_line: cte_end,
            code: cap_chars(cte_slice, CODE_CHARS),
            impl_text: cap_bytes(cte_slice, IMPL_CAP),
        });
        w.advance_to(after_body);
        let next = w.rest();
        if let Some(after_comma) = next.strip_prefix(',') {
            w.advance_to(after_comma);
        } else {
            break;
        }
    }
}

/// Parse a `sqlc`, `HugSQL`, or `Yesql` query annotation from the body of a
/// SQL comment (after `--` or inside `/* ... */`).
///
/// Supported forms:
/// - `-- name: GetUserById :one` (`sqlc` / `Yesql` / `aiosql`)
/// - `-- name: users-by-country` (`Yesql`, no trailing prose)
/// - `-- :name get-user :? :1` (`HugSQL`)
/// - `/* name: GetUserById :one */` (`sqlc` block comment)
fn parse_query_annotation(comment_body: &str) -> Option<String> {
    let body = comment_body.trim();
    let (rest, is_hugsql) = if let Some(after) = body.strip_prefix(":name") {
        if !after.starts_with(char::is_whitespace) {
            return None;
        }
        (after.trim_start(), true)
    } else if body.len() >= 5
        && body
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("name:"))
    {
        let after = &body[5..];
        if !after.starts_with(char::is_whitespace) {
            return None;
        }
        (after.trim_start(), false)
    } else {
        return None;
    };
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() || name.chars().count() > 120 {
        return None;
    }
    let first = name.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let valid_chars = name.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'-' | b'?' | b'!' | b'.')
            || (is_hugsql && b == b'*')
    });
    if !valid_chars {
        return None;
    }
    // Reject prose comments like `-- name: the user's full name`: anything
    // after the query name on the same line must be empty, a `:tag` (sqlc /
    // HugSQL), or a trailing `--` comment.
    let trailing = rest[name_end..].trim();
    if !trailing.is_empty() && !trailing.starts_with(':') && !trailing.starts_with("--") {
        return None;
    }
    Some(name.to_string())
}

/// Extract `sqlc` / `HugSQL` / `Yesql` named query annotations from `full_text`,
/// skipping comments that appear inside string literals. Returns `true` when
/// at least one named query symbol was emitted.
fn extract_named_queries(
    full_text: &str,
    base_line: usize,
    stmt_end_line: usize,
    symbols: &mut Vec<SqlSym>,
) -> bool {
    let bytes = full_text.as_bytes();
    let mut hits: Vec<(usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                let start = i;
                let mut end = i + 2;
                while end < bytes.len() && bytes[end] != b'\n' {
                    end += 1;
                }
                if let Some(name) = parse_query_annotation(&full_text[i + 2..end]) {
                    hits.push((start, name));
                }
                i = end;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let start = i;
                let next = skip_sql_atom(bytes, i).unwrap_or(bytes.len());
                if next >= start + 4 && &bytes[next - 2..next] == b"*/" {
                    let body = &full_text[start + 2..next - 2];
                    if !body.contains('\n') {
                        if let Some(name) = parse_query_annotation(body) {
                            hits.push((start, name));
                        }
                    }
                }
                i = next;
            }
            b'\'' | b'"' | b'`' | b'$' => {
                if let Some(next) = skip_sql_atom(bytes, i) {
                    i = next;
                    continue;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if hits.is_empty() {
        return false;
    }
    let mut emitted = false;
    for idx in 0..hits.len() {
        let (start, ref name) = hits[idx];
        let end = hits
            .get(idx + 1)
            .map(|(o, _)| *o)
            .unwrap_or(full_text.len());
        let slice = full_text[start..end].trim_end();
        // A comment with no SQL following it is not a query.
        if trim_sql_noise(slice).is_empty() {
            continue;
        }
        let q_line = line_of(full_text, slice, base_line);
        let q_end = end_line_of(full_text, slice, base_line)
            .min(stmt_end_line)
            .max(q_line);
        symbols.push(SqlSym {
            name: name.clone(),
            kind: "query",
            line: q_line,
            end_line: q_end,
            code: cap_chars(slice, CODE_CHARS),
            impl_text: cap_bytes(slice, IMPL_CAP),
        });
        emitted = true;
    }
    emitted
}

fn parse_ident(s: &str) -> Option<(String, &str)> {
    let mut chars = s.chars();
    let c = chars.next()?;
    match c {
        '"' | '`' => {
            let mut name = String::new();
            let mut i = c.len_utf8();
            while i < s.len() {
                let ch = s[i..].chars().next()?;
                let n = i + ch.len_utf8();
                if ch == c {
                    if s[n..].starts_with(c) {
                        name.push(c);
                        i = n + c.len_utf8();
                        continue;
                    }
                    return Some((name, &s[n..]));
                }
                name.push(ch);
                i = n;
            }
            None
        }
        '[' => {
            let end = s.find(']')?;
            Some((s[1..end].to_string(), &s[end + 1..]))
        }
        ch if ch.is_ascii_alphabetic() || ch == '_' => {
            let end = s
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(s.len());
            Some((s[..end].to_string(), &s[end..]))
        }
        _ => None,
    }
}

fn cap_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}

fn cap_bytes(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut cut = n;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s[..cut].to_string()
}

/// Same record shape as `code::emit_code_doc`: one file document plus one
/// document per declaration. `impl` is the statement itself, so a large file
/// whose stored body dropped the `COPY` payload still cites the source line.
fn emit(logical: &Path, scan: &ScanOut, sink: Sink) -> ExtractStats {
    let mut stats = ExtractStats::default();
    let title = logical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("source")
        .to_string();
    let mut fields = Map::new();
    fields.insert("title".into(), Value::String(title.clone()));
    fields.insert("language".into(), Value::String("sql".into()));
    if !scan.symbols.is_empty() {
        let mut seen = std::collections::HashSet::new();
        let mut defs: Vec<String> = scan
            .symbols
            .iter()
            .filter(|s| seen.insert((s.kind, s.name.as_str())))
            .map(|s| format!("{} {}", s.kind, s.name))
            .collect();
        for (_table, col) in &scan.columns {
            if seen.insert(("column", col.as_str())) {
                defs.push(format!("column {col}"));
            }
        }
        fields.insert("defs".into(), Value::String(defs.join("\n")));
        let arr: Vec<Value> = scan
            .symbols
            .iter()
            .map(|s| {
                let mut m = Map::new();
                m.insert("name".into(), Value::String(s.name.clone()));
                m.insert("kind".into(), Value::String(s.kind.to_string()));
                m.insert("line".into(), Value::Number((s.line as u64).into()));
                m.insert("start_line".into(), Value::Number((s.line as u64).into()));
                m.insert("end_line".into(), Value::Number((s.end_line as u64).into()));
                Value::Object(m)
            })
            .collect();
        fields.insert("symbols".into(), Value::Array(arr));
        fields.insert(
            "symbol_count".into(),
            Value::Number((scan.symbols.len() as u64).into()),
        );
    }
    if !scan.columns.is_empty() {
        let mut seen_cols = std::collections::HashSet::new();
        let mut col_vals = Vec::with_capacity(scan.columns.len() * 2);
        for (table, col) in &scan.columns {
            let qualified = format!("{table}.{col}");
            if seen_cols.insert(qualified.clone()) {
                col_vals.push(Value::String(qualified));
            }
            if seen_cols.insert(col.clone()) {
                col_vals.push(Value::String(col.clone()));
            }
        }
        fields.insert("columns".into(), Value::Array(col_vals));
    }
    fields.insert("body".into(), Value::String(scan.body.clone()));
    let line_count = scan.body.lines().count() as u64;
    if line_count > 0 {
        fields.insert("start_line".into(), Value::Number(1.into()));
        fields.insert("end_line".into(), Value::Number(line_count.into()));
    }
    stats.records += 1;
    if !sink(RawRecord {
        fields,
        locator: "code".into(),
        group: None,
        origin: FieldOrigin::Extractor,
    }) {
        return stats;
    }

    let mut emitted = std::collections::HashSet::new();
    for s in &scan.symbols {
        if s.code.is_empty() {
            continue;
        }
        let locator = format!("code:{}:{}", s.line, s.name);
        if !emitted.insert(locator.clone()) {
            continue;
        }
        let mut sf = Map::new();
        sf.insert("title".into(), Value::String(s.name.clone()));
        // Basename here; stamp time rewrites it to the repo-relative path
        // when it still matches that basename (#2351).
        sf.insert("path".into(), Value::String(title.clone()));
        sf.insert("language".into(), Value::String("sql".into()));
        sf.insert("name".into(), Value::String(s.name.clone()));
        sf.insert("kind".into(), Value::String(s.kind.to_string()));
        sf.insert("line".into(), Value::Number((s.line as u64).into()));
        sf.insert("start_line".into(), Value::Number((s.line as u64).into()));
        sf.insert("end_line".into(), Value::Number((s.end_line as u64).into()));
        sf.insert("code".into(), Value::String(s.code.clone()));
        if !s.impl_text.is_empty() {
            sf.insert("impl".into(), Value::String(s.impl_text.clone()));
        }
        stats.records += 1;
        if !sink(RawRecord {
            fields: sf,
            locator,
            group: None,
            origin: FieldOrigin::Extractor,
        }) {
            return stats;
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sniff::{self, Family};

    fn write(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn indexed(path: &Path) -> (crate::extract::ExtractStats, Vec<crate::extract::RawRecord>) {
        let sn = sniff::sniff(path).unwrap();
        let mut recs = Vec::new();
        let stats = crate::extract::extract(path, &sn, None, &mut |r| {
            recs.push(r);
            true
        })
        .unwrap();
        (stats, recs)
    }

    #[test]
    fn ddl_symbols_include_qualified_and_quoted_names() {
        let sql = "CREATE TABLE public.rules (id int);\n\
                   CREATE OR REPLACE VIEW \"Odd Name\" AS SELECT 1;\n\
                   CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_rules ON rules (id);\n\
                   CREATE SEQUENCE IF NOT EXISTS rules_id_seq;\n\
                   CREATE SCHEMA app;\n\
                   CREATE TYPE rule_status AS ENUM ('on');\n\
                   CREATE TRIGGER rules_touch AFTER INSERT ON rules FOR EACH ROW EXECUTE FUNCTION touch();\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "schema.sql", sql);
        let (stats, recs) = indexed(&path);
        assert!(stats.refusal.is_none());
        assert!(stats.records >= 7, "{stats:?}");
        let defs = recs
            .iter()
            .find_map(|r| r.fields.get("defs").and_then(|v| v.as_str()))
            .unwrap_or("");
        for want in [
            "table rules",
            "view Odd Name",
            "index idx_rules",
            "sequence rules_id_seq",
            "schema app",
            "type rule_status",
            "trigger rules_touch",
        ] {
            assert!(defs.contains(want), "missing {want} in {defs}");
        }
        let table = recs
            .iter()
            .find(|r| r.fields.get("name").and_then(|v| v.as_str()) == Some("rules"))
            .expect("table symbol");
        assert_eq!(table.fields["start_line"], table.fields["line"]);
        assert!(table.fields.get("end_line").is_some());
        let file = recs.iter().find(|r| r.locator == "code").expect("file doc");
        assert_eq!(file.fields["start_line"], serde_json::json!(1));
    }

    #[test]
    fn a_copy_dump_with_schema_indexes_the_table_and_skips_the_rows() {
        let sql = "CREATE TABLE users (id int, email text);\n\
                   COPY users (id, email) FROM stdin;\n\
                   1\tann@example.com\n\
                   \\.\n\
                   CREATE INDEX idx_users_email ON users (email);\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "dump.sql", sql);
        let sn = sniff::sniff(&path).unwrap();
        assert_eq!(sn.family, Family::SqlDump);
        let (stats, recs) = indexed(&path);
        assert!(stats.records > 0, "schema in a COPY dump must not be junk");
        assert!(stats.refusal.is_none(), "{stats:?}");
        let defs = recs
            .iter()
            .find_map(|r| r.fields.get("defs").and_then(|v| v.as_str()))
            .unwrap_or("");
        assert!(
            defs.contains("table users") && defs.contains("index idx_users_email"),
            "{defs}"
        );
        // The indexed body is the source we kept. Row text may remain when
        // the file is small; the structured row fields must not.
        assert!(
            recs.iter().all(|r| r.fields.get("email").is_none()),
            "COPY rows are not dump fields: {recs:?}"
        );
    }

    #[test]
    fn a_data_only_copy_dump_is_skipped_with_a_reason() {
        let sql = "COPY users (id, email) FROM stdin;\n1\tann@example.com\n\\.\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "rows.sql", sql);
        let sn = sniff::sniff(&path).unwrap();
        assert_eq!(sn.family, Family::SqlDump);
        let (stats, recs) = indexed(&path);
        assert_eq!(stats.records, 0);
        assert!(recs.is_empty());
        assert_eq!(
            stats.refusal.as_deref(),
            Some(DATA_ONLY_DUMP_REASON),
            "{stats:?}"
        );
    }

    #[test]
    fn an_insert_dump_still_yields_rows() {
        let sql = "CREATE TABLE users (id int, name text);\n\
                   INSERT INTO users VALUES (1,'ann');\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "dump.sql", sql);
        let (stats, recs) = indexed(&path);
        assert_eq!(stats.records, 1, "{recs:?}");
        assert_eq!(recs[0].fields["name"], serde_json::json!("ann"));
    }

    #[test]
    fn a_procedure_whose_body_inserts_is_a_function_symbol() {
        let sql = "CREATE PROCEDURE seed_rules()\n\
                   BEGIN\n\
                     INSERT INTO rules VALUES (1);\n\
                   END;\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "seed.sql", sql);
        let sn = sniff::sniff(&path).unwrap();
        // The INSERT is not dollar-quoted, so the probe may call this a dump.
        // Either way the procedure has to be indexed, not junked.
        let (stats, recs) = indexed(&path);
        assert!(
            stats.records > 0,
            "family {:?} junked the procedure",
            sn.family
        );
        let defs = recs
            .iter()
            .find_map(|r| r.fields.get("defs").and_then(|v| v.as_str()))
            .unwrap_or("");
        assert!(
            defs.contains("procedure seed_rules"),
            "{defs} family {:?}",
            sn.family
        );
    }

    #[test]
    fn a_multibyte_head_is_not_sliced_at_a_keyword_width() {
        // The dump probes compare a fixed byte prefix of the statement head
        // against an ASCII keyword. `insert` is six bytes and `copy` is four,
        // so a head starting with a CJK character used to be sliced through
        // the middle of that character (#2547).
        for head in ["### 请先删除旧表", "### 删", "中文注释", "请先删除"] {
            assert!(!starts_with_kw(head, "insert"), "{head}");
            assert!(!starts_with_kw(head, "copy"), "{head}");
            // `Words::eat` slices at the same widths for `create` / `table`.
            assert!(match_create(head).is_none(), "{head}");
        }
    }

    #[test]
    fn a_cjk_headed_migration_is_indexed_instead_of_aborting_the_run() {
        // #2547: the first line is a comment the SQL noise stripper does not
        // recognise (`###`), so it is its own statement whose head is CJK and
        // every keyword probe sliced into the middle of the character. The
        // statements after it still have to be indexed.
        let sql = "### 请先删除旧表;\n\
                   -- 中文字段整改：演示复现\n\
                   CREATE TABLE t (id int);\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "V1__cjk_head.sql", sql);
        let (stats, recs) = indexed(&path);
        assert!(stats.refusal.is_none(), "{stats:?}");
        let defs = recs
            .iter()
            .find_map(|r| r.fields.get("defs").and_then(|v| v.as_str()))
            .unwrap_or("");
        assert!(defs.contains("table t"), "{defs}");
    }

    #[test]
    fn cjk_comment_head_does_not_panic_or_hang() {
        // Keep the recognized-comment compatibility control from #2586, and
        // also require SQL symbol extraction for the formerly panicking heads.
        // An ALTER-only file can take the prose route and miss both probes.
        for (sql, expect_table) in [
            (
                "-- 中文字段整改：演示复现\nALTER TABLE t ADD COLUMN c VARCHAR(64);\n",
                false,
            ),
            ("### 请先删除旧表;\nCREATE TABLE t (id int);\n", true),
            ("中文注释;\nCREATE TABLE t (id int);\n", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = write(dir.path(), "cjk.sql", sql);
            let (stats, recs) = indexed(&path);
            assert!(stats.records > 0, "CJK comment file must be indexed safely");
            assert!(!recs.is_empty(), "records must not be empty");
            assert!(stats.refusal.is_none(), "{stats:?}");
            if expect_table {
                assert!(
                    recs.iter().any(|r| r
                        .fields
                        .get("defs")
                        .and_then(|v| v.as_str())
                        .is_some_and(|defs| defs.contains("table t"))),
                    "the regression must exercise SQL extraction, not prose fallback"
                );
            }
        }
    }

    fn direct(path: &Path, logical: &Path) -> (ExtractStats, Vec<crate::extract::RawRecord>) {
        let mut recs = Vec::new();
        let stats = extract(path, logical, false, &mut |r| {
            recs.push(r);
            true
        })
        .unwrap();
        (stats, recs)
    }

    fn inserts(min_bytes: usize) -> String {
        let mut sql = String::from("-- default settings\n");
        let mut i = 0usize;
        while sql.len() <= min_bytes {
            sql.push_str(&format!(
                "INSERT INTO settings (key, value) VALUES ('key_{i}', 'value_{i}');\n"
            ));
            i += 1;
        }
        sql
    }

    fn body_of(recs: &[crate::extract::RawRecord]) -> &str {
        recs.iter()
            .find(|r| r.locator == "code")
            .and_then(|r| r.fields.get("body"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    /// #2877: a small `INSERT`-only seed migration is source, not a dump.
    /// Fail-before: `extract` returned no records for any schema-less file
    /// with row data.
    #[test]
    fn a_small_insert_only_seed_file_is_indexed_as_one_sql_document() {
        let sql = "INSERT INTO settings (key, value) VALUES ('theme', 'dark');\n\
                   INSERT INTO settings (key, value) VALUES ('locale', 'en-GB');\n\
                   UPDATE settings SET value = 'on' WHERE key = 'beta';\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "settings.sql", sql);
        let (stats, recs) = direct(&path, Path::new("settings.sql"));
        assert_eq!(stats.records, 1, "{recs:?}");
        assert_eq!(recs[0].fields["language"], serde_json::json!("sql"));
        let body = body_of(&recs);
        assert!(body.contains("'dark'") && body.contains("en-GB"), "{body}");
    }

    /// #2877: the size line. Over [`SEED_MAX_BYTES`] an `INSERT`-only file
    /// is indexed only under a migration / seed path, and past
    /// [`MIGRATION_SEED_MAX_BYTES`] it is a dump everywhere.
    #[test]
    fn insert_only_files_past_the_seed_size_need_a_migration_path() {
        let dir = tempfile::tempdir().unwrap();
        let medium = inserts(SEED_MAX_BYTES as usize + 1024);
        let path = write(dir.path(), "medium.sql", &medium);

        let (stats, _) = direct(&path, Path::new("exports/data.sql"));
        assert_eq!(
            stats.records, 0,
            "a medium INSERT file outside migrations is a dump"
        );

        for logical in [
            "db/migrations/0004_seed_settings.sql",
            "db/migrate/20240101120000_defaults.sql",
            "src/main/resources/db/V4__defaults.sql",
            "seeders/defaults.sql",
        ] {
            let (stats, recs) = direct(&path, Path::new(logical));
            assert_eq!(stats.records, 1, "{logical} must be indexed");
            assert!(body_of(&recs).contains("'value_7'"), "{logical}");
        }

        let large = inserts(MIGRATION_SEED_MAX_BYTES as usize + 1024);
        let path = write(dir.path(), "large.sql", &large);
        let (stats, recs) = direct(&path, Path::new("db/migrations/V9__big_seed.sql"));
        assert_eq!(stats.records, 0, "a dump past the body cap stays skipped");
        assert!(recs.is_empty());
    }

    /// #2877: `COPY … FROM stdin` is bulk row data even when tiny and under
    /// a migration path, so it keeps the data-only refusal.
    #[test]
    fn a_copy_block_is_never_a_seed_migration() {
        let sql = "COPY settings (key, value) FROM stdin;\ntheme\tdark\n\\.\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "copy.sql", sql);
        let (stats, recs) = direct(&path, Path::new("migrations/V2__seed.sql"));
        assert_eq!(stats.records, 0, "{recs:?}");
    }

    /// #2877 end to end: the field-report shape (comment header, quoted
    /// schema-qualified table, column list) through sniff + dispatch is
    /// searchable and not refused.
    #[test]
    fn an_insert_only_migration_is_searchable_through_autoindex() {
        let sql = "-- Seed default settings\n\
                   INSERT INTO \"public\".\"settings\" (\"key\", \"value\") VALUES ('theme', 'dark');\n\
                   INSERT INTO \"public\".\"settings\" (\"key\", \"value\") VALUES ('retention_days', '30');\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "V3__seed_settings.sql", sql);
        let (stats, recs) = indexed(&path);
        assert!(stats.refusal.is_none(), "{stats:?}");
        assert!(stats.records > 0, "{stats:?}");
        assert!(
            recs.iter().any(|r| r
                .fields
                .values()
                .any(|v| v.as_str().is_some_and(|s| s.contains("retention_days")))),
            "seed text must be indexed: {recs:?}"
        );
    }

    #[test]
    fn migration_paths_and_names() {
        for yes in [
            "migrations/x.sql",
            "db/migrate/x.sql",
            "prisma/migrations/20240101_init/migration.sql",
            "database/seeds/x.sql",
            "V1__init.sql",
            "V1.2__init.sql",
            "R__views.sql",
            "0001_defaults.sql",
            "20240101120000-defaults.sql",
            "seed.sql",
        ] {
            assert!(is_migration_path(Path::new(yes)), "{yes}");
        }
        for no in [
            "dump.sql",
            "backup/full.sql",
            "v1.sql",
            "12_x.sql",
            "vacuum__x.sql",
        ] {
            assert!(!is_migration_path(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn create_ddl_covers_all_object_kinds_and_quoted_names() {
        let sql = "\
CREATE TEMP TABLE \"public\".\"users\" (id bigint PRIMARY KEY, email text NOT NULL);
CREATE UNLOGGED TABLE `orders` (id bigint);
CREATE MATERIALIZED VIEW IF NOT EXISTS analytics.daily_rev AS SELECT 1;
CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_users_email ON users (email);
CREATE INDEX ON users (id);
CREATE OR REPLACE FUNCTION public.compute_tax(a numeric) RETURNS numeric AS $$ SELECT a; $$ LANGUAGE sql;
CREATE OR REPLACE PROCEDURE archive_orders() LANGUAGE sql AS $$ SELECT 1; $$;
CREATE CONSTRAINT TRIGGER trg_orders AFTER INSERT ON orders FOR EACH ROW EXECUTE FUNCTION touch();
CREATE TYPE public.order_status AS ENUM ('open', 'closed');
CREATE DOMAIN public.email_addr AS text CHECK (VALUE ~ '^.+@.+$');
CREATE SCHEMA IF NOT EXISTS billing;
CREATE SCHEMA AUTHORIZATION app_owner;
CREATE SEQUENCE IF NOT EXISTS public.inv_seq START 100;
CREATE POLICY \"tenant_read\" ON public.orders USING (true);
CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\";
";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "all_ddl.sql", sql);
        let (stats, recs) = direct(&path, Path::new("schema/all_ddl.sql"));
        assert!(stats.refusal.is_none());
        let defs = recs
            .iter()
            .find_map(|r| r.fields.get("defs").and_then(|v| v.as_str()))
            .unwrap_or("");
        for want in [
            "table users",
            "table orders",
            "view daily_rev",
            "index idx_users_email",
            "function compute_tax",
            "procedure archive_orders",
            "trigger trg_orders",
            "type order_status",
            "domain email_addr",
            "schema billing",
            "schema app_owner",
            "sequence inv_seq",
            "policy tenant_read",
            "extension uuid-ossp",
        ] {
            assert!(defs.contains(want), "missing `{want}` in:\n{defs}");
        }
        assert!(
            !defs.contains("index ON"),
            "anonymous index must not capture ON as symbol:\n{defs}"
        );
    }

    #[test]
    fn create_table_extracts_columns_constraints_exact_lines_and_caps_wide_tables() {
        let sql = "\
-- Core users table
CREATE TABLE \"public\".\"users\" (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email varchar(255) NOT NULL DEFAULT 'a,b@example.com', -- comment, with comma
    stripe_customer_id text UNIQUE,
    total_cents numeric(12, 2) DEFAULT 0.00,
    \"check\" boolean DEFAULT false,
    `key` text,
    CONSTRAINT fk_users_org FOREIGN KEY (org_id) REFERENCES orgs(id),
    PRIMARY KEY (id),
    UNIQUE (email),
    CHECK (total_cents >= 0),
    INDEX idx_email (email),
    LIKE base_users INCLUDING ALL
);
";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "users.sql", sql);
        let (stats, recs) = direct(&path, Path::new("schema/users.sql"));
        assert!(stats.refusal.is_none());
        assert!(stats.records >= 8, "{stats:?}");
        let file = recs.iter().find(|r| r.locator == "code").unwrap();
        let defs = file.fields["defs"].as_str().unwrap();
        for want in [
            "table users",
            "column users.id",
            "column id",
            "column users.email",
            "column email",
            "column users.stripe_customer_id",
            "column stripe_customer_id",
            "column users.total_cents",
            "column users.check",
            "column users.key",
            "constraint fk_users_org",
        ] {
            assert!(defs.contains(want), "missing `{want}` in:\n{defs}");
        }
        for bad in [
            "column users.PRIMARY",
            "column users.UNIQUE",
            "column users.CHECK",
            "column users.INDEX",
            "column users.LIKE",
        ] {
            assert!(
                !defs.contains(bad),
                "table constraint misparsed as column `{bad}`:\n{defs}"
            );
        }
        let cols = file.fields["columns"].as_array().unwrap();
        assert!(cols.iter().any(|v| v == "users.stripe_customer_id"));
        assert!(cols.iter().any(|v| v == "stripe_customer_id"));

        // Exact line check: `email` is on line 4, `stripe_customer_id` is on line 5.
        let email_rec = recs
            .iter()
            .find(|r| r.fields.get("name").and_then(Value::as_str) == Some("users.email"))
            .expect("users.email declaration record");
        assert_eq!(email_rec.fields["kind"], serde_json::json!("column"));
        assert_eq!(email_rec.fields["line"], serde_json::json!(4));
        let stripe_rec = recs
            .iter()
            .find(|r| {
                r.fields.get("name").and_then(Value::as_str) == Some("users.stripe_customer_id")
            })
            .expect("users.stripe_customer_id declaration record");
        assert_eq!(stripe_rec.fields["line"], serde_json::json!(5));

        // Cap check: a 250-column table caps at MAX_COLUMNS_PER_TABLE (200).
        let mut wide = String::from("CREATE TABLE huge (\n");
        for i in 0..250 {
            if i > 0 {
                wide.push_str(",\n");
            }
            wide.push_str(&format!("  col_{i} int"));
        }
        wide.push_str("\n);\n");
        let wide_path = write(dir.path(), "wide.sql", &wide);
        let (_, wide_recs) = direct(&wide_path, Path::new("schema/wide.sql"));
        let col_sym_count = wide_recs
            .iter()
            .filter(|r| r.fields.get("kind").and_then(Value::as_str) == Some("column"))
            .count();
        assert_eq!(col_sym_count, MAX_COLUMNS_PER_TABLE);
    }

    #[test]
    fn alter_table_extracts_table_added_columns_and_constraints() {
        let sql = "\
ALTER TABLE IF EXISTS ONLY \"public\".\"users\"
    ADD COLUMN IF NOT EXISTS stripe_customer_id text NOT NULL,
    ADD billing_email varchar(255) DEFAULT 'a,b@c.com',
    ADD CONSTRAINT fk_users_org FOREIGN KEY (org_id) REFERENCES orgs(id),
    ADD PRIMARY KEY (id),
    ADD UNIQUE (billing_email),
    ADD CHECK (billing_email <> ''),
    DROP COLUMN legacy_flag;
ALTER TABLE orders ADD COLUMN (shipped_at timestamptz, tracking_code text);
";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "002_alter_users.sql", sql);
        let (stats, recs) = direct(&path, Path::new("migrations/002_alter_users.sql"));
        assert!(stats.refusal.is_none());
        let file = recs.iter().find(|r| r.locator == "code").unwrap();
        let defs = file.fields["defs"].as_str().unwrap();
        for want in [
            "alter_table users",
            "column users.stripe_customer_id",
            "column stripe_customer_id",
            "column users.billing_email",
            "column billing_email",
            "constraint fk_users_org",
            "alter_table orders",
            "column orders.shipped_at",
            "column orders.tracking_code",
        ] {
            assert!(defs.contains(want), "missing `{want}` in:\n{defs}");
        }
        for bad in [
            "column users.PRIMARY",
            "column users.UNIQUE",
            "column users.CHECK",
            "column users.legacy_flag",
        ] {
            assert!(!defs.contains(bad), "unexpected `{bad}` in:\n{defs}");
        }
        let stripe = recs
            .iter()
            .find(|r| {
                r.fields.get("name").and_then(Value::as_str) == Some("users.stripe_customer_id")
            })
            .unwrap();
        assert_eq!(stripe.fields["line"], serde_json::json!(2));
        let fk = recs
            .iter()
            .find(|r| r.fields.get("name").and_then(Value::as_str) == Some("fk_users_org"))
            .unwrap();
        assert_eq!(fk.fields["kind"], serde_json::json!("constraint"));
        assert_eq!(fk.fields["line"], serde_json::json!(4));
    }

    #[test]
    fn ctes_and_dbt_models_extract_chained_recursive_and_view_ctes() {
        let dbt_sql = "\
{{ config(materialized='table') }}
{# daily revenue rollup #}
WITH
  raw_orders AS (
    SELECT * FROM {{ ref('stg_orders') }}
  ),
  paid_orders (order_id, amount) AS MATERIALIZED (
    SELECT id, amount FROM raw_orders WHERE status = 'paid'
  ),
  totals AS NOT MATERIALIZED (
    SELECT SUM(amount) AS revenue FROM paid_orders
  )
SELECT * FROM totals;
";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "fct_revenue.sql", dbt_sql);
        let (stats, recs) = indexed(&path);
        assert!(stats.refusal.is_none());
        let file = recs.iter().find(|r| r.locator == "code").unwrap();
        assert_eq!(file.fields["language"], serde_json::json!("sql"));
        let defs = file.fields["defs"].as_str().unwrap();
        for want in ["cte raw_orders", "cte paid_orders", "cte totals"] {
            assert!(defs.contains(want), "missing `{want}` in:\n{defs}");
        }
        let raw_rec = recs
            .iter()
            .find(|r| r.fields.get("name").and_then(Value::as_str) == Some("raw_orders"))
            .unwrap();
        assert_eq!(raw_rec.fields["line"], serde_json::json!(4));
        let paid_rec = recs
            .iter()
            .find(|r| r.fields.get("name").and_then(Value::as_str) == Some("paid_orders"))
            .unwrap();
        assert_eq!(paid_rec.fields["line"], serde_json::json!(7));

        // Recursive CTE + CTE inside CREATE VIEW + non-CTE WITH clause must not false-positive.
        let rec_sql = "\
WITH RECURSIVE org_tree AS (
    SELECT id, parent_id FROM orgs WHERE parent_id IS NULL
    UNION ALL
    SELECT o.id, o.parent_id FROM orgs o JOIN org_tree t ON o.parent_id = t.id
)
SELECT * FROM org_tree;

CREATE OR REPLACE VIEW v_summary AS
WITH base_rows AS (SELECT 1 AS x)
SELECT * FROM base_rows;

CREATE TABLE tz_test (ts timestamp WITH TIME ZONE);
";
        let path2 = write(dir.path(), "recursive.sql", rec_sql);
        let (_, recs2) = direct(&path2, Path::new("queries/recursive.sql"));
        let defs2 = recs2.iter().find(|r| r.locator == "code").unwrap().fields["defs"]
            .as_str()
            .unwrap();
        assert!(defs2.contains("cte org_tree"), "{defs2}");
        assert!(defs2.contains("view v_summary"), "{defs2}");
        assert!(defs2.contains("cte base_rows"), "{defs2}");
        assert!(!defs2.contains("cte TIME"), "{defs2}");
    }

    #[test]
    fn sqlc_hugsql_and_yesql_named_queries_emit_query_symbols() {
        let sql = "\
-- Queries for user management.

-- name: GetUserById :one
SELECT id, email FROM users WHERE id = $1;

-- name: CreateUser :one
INSERT INTO users (email, name)
VALUES ($1, $2)
RETURNING id, email;

/* name: DeleteUser :exec */
DELETE FROM users WHERE id = $1;

-- name: users-by-country
SELECT id FROM users WHERE country = :country;

-- name: the user's display name is optional
SELECT '-- name: NotAQuery :one' AS lit;
";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "users_queries.sql", sql);
        let (stats, recs) = direct(&path, Path::new("queries/users_queries.sql"));
        assert!(stats.refusal.is_none());
        let defs = recs.iter().find(|r| r.locator == "code").unwrap().fields["defs"]
            .as_str()
            .unwrap();
        for want in [
            "query GetUserById",
            "query CreateUser",
            "query DeleteUser",
            "query users-by-country",
        ] {
            assert!(defs.contains(want), "missing `{want}` in:\n{defs}");
        }
        assert!(
            !defs.contains("query the"),
            "prose comment false-matched:\n{defs}"
        );
        assert!(
            !defs.contains("NotAQuery"),
            "string literal false-matched:\n{defs}"
        );

        let get_rec = recs
            .iter()
            .find(|r| r.fields.get("name").and_then(Value::as_str) == Some("GetUserById"))
            .unwrap();
        assert_eq!(get_rec.fields["kind"], serde_json::json!("query"));
        assert_eq!(get_rec.fields["line"], serde_json::json!(3));

        // HugSQL multi-query file without semicolons.
        let hug = "\
-- :name get-user :? :1
SELECT * FROM users WHERE id = :id

-- :name create-user! :! :n
INSERT INTO users (email) VALUES (:email)
";
        let hug_path = write(dir.path(), "hug.sql", hug);
        let (_, hug_recs) = direct(&hug_path, Path::new("queries/hug.sql"));
        let hug_defs = hug_recs
            .iter()
            .find(|r| r.locator == "code")
            .unwrap()
            .fields["defs"]
            .as_str()
            .unwrap();
        assert!(hug_defs.contains("query get-user"), "{hug_defs}");
        assert!(hug_defs.contains("query create-user!"), "{hug_defs}");
        let create_hug = hug_recs
            .iter()
            .find(|r| r.fields.get("name").and_then(Value::as_str) == Some("create-user!"))
            .unwrap();
        assert_eq!(create_hug.fields["line"], serde_json::json!(4));
    }

    #[test]
    fn pg_dump_header_select_with_copy_only_stays_refused() {
        let sql = "SET statement_timeout = 0;\n\
                   SELECT pg_catalog.set_config('search_path', '', false);\n\
                   COPY users (id, email) FROM stdin;\n\
                   1\tann@example.com\n\
                   \\.\n";
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "pgdump_data_only.sql", sql);
        let (stats, recs) = indexed(&path);
        assert_eq!(stats.records, 0);
        assert!(recs.is_empty());
        assert_eq!(stats.refusal.as_deref(), Some(DATA_ONLY_DUMP_REASON));
    }
}
