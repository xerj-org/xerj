//! pgvector source: a Postgres table with a `vector(n)` column.
//!
//! * describe: the key column (`--id-column`, else the primary key), the
//!   vector column (`--vector-column`, else the only `vector` column), its
//!   declared dimension (`atttypmod`), the similarity from the operator class
//!   of an index on that column (`vector_cosine_ops` / `vector_ip_ops` /
//!   `vector_l2_ops`), and `count(*)`.
//! * page: keyset pagination, `WHERE key > $cursor ORDER BY key LIMIT n`,
//!   cursor = the last key as text cast back to the key's own type, so the
//!   order is the column's native order and the scan uses its index.
//! * top1: `ORDER BY vec <=>|<#>|<-> $q::vector LIMIT 1`.
//!
//! Connects through [`xerj_sources::pg::wire::PgConn`] (pure-Rust Postgres
//! wire client with rustls TLS, so `sslmode=require` / `prefer` / `disable`
//! work without pulling a second Postgres crate or C/libpq dependency). Every
//! identifier is validated and double-quoted; values are escaped with
//! [`xerj_sources::pg::wire::literal`].

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Value};
use xerj_sources::pg::wire::{ident, literal, PgConn};
use xerj_sources::spec::parse_url_with_password;

use super::{Page, Point, Similarity, Source, SourceInfo};

pub struct PgVector {
    conn: PgConn,
    table: String,
    schema: String,
    id_col: Option<String>,
    vec_col: Option<String>,
    id_type: String,
    sim: Similarity,
}

fn ident_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn cell_opt(row: &[Option<String>], idx: usize) -> Option<&str> {
    row.get(idx).and_then(|c| c.as_deref())
}

fn cell_str<'a>(row: &'a [Option<String>], idx: usize, name: &str) -> Result<&'a str> {
    cell_opt(row, idx).ok_or_else(|| anyhow!("missing `{name}` in Postgres row"))
}

/// `table` or `schema.table` → (schema, table), validated.
pub(crate) fn split_table(t: &str) -> Result<(String, String)> {
    let (s, n) = match t.split_once('.') {
        Some((s, n)) => (s.to_string(), n.to_string()),
        None => ("public".to_string(), t.to_string()),
    };
    if !ident_ok(&s) || !ident_ok(&n) {
        bail!(
            "--pgvector-table `{t}`: use letters, digits and underscores (schema.table optional)"
        );
    }
    Ok((s, n))
}

/// Parse pgvector's text form `[1,2,3]`.
pub(crate) fn parse_vector_text(s: &str) -> Result<Vec<f32>> {
    let t = s.trim().trim_start_matches('[').trim_end_matches(']');
    if t.is_empty() {
        return Ok(Vec::new());
    }
    t.split(',')
        .map(|x| {
            x.trim()
                .parse::<f32>()
                .map_err(|_| anyhow!("bad vector component `{x}`"))
        })
        .collect()
}

fn vector_text(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 10 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

pub(crate) fn opclass_similarity(op: &str) -> Option<Similarity> {
    match op {
        "vector_cosine_ops" | "halfvec_cosine_ops" => Some(Similarity::Cosine),
        "vector_ip_ops" | "halfvec_ip_ops" => Some(Similarity::MaxInnerProduct),
        "vector_l2_ops" | "halfvec_l2_ops" => Some(Similarity::L2),
        _ => None,
    }
}

impl PgVector {
    pub fn new(
        conn_url: &str,
        table: &str,
        id_col: Option<String>,
        vec_col: Option<String>,
    ) -> Result<Self> {
        for c in [&id_col, &vec_col].into_iter().flatten() {
            if !ident_ok(c) {
                bail!("column name `{c}`: use letters, digits and underscores");
            }
        }
        let (schema, table) = split_table(table)?;
        let (cp, url_pw) = parse_url_with_password(conn_url)?;
        let password =
            url_pw.or_else(|| std::env::var("PGPASSWORD").ok().filter(|s| !s.is_empty()));
        let conn =
            PgConn::connect(&cp, password.as_deref(), false).context("connecting to Postgres")?;
        Ok(PgVector {
            conn,
            table,
            schema,
            id_col,
            vec_col,
            id_type: String::new(),
            sim: Similarity::Cosine,
        })
    }

    fn fq(&self) -> String {
        format!("{}.{}", ident(&self.schema), ident(&self.table))
    }

    fn op(&self) -> &'static str {
        match self.sim {
            Similarity::Cosine => "<=>",
            Similarity::MaxInnerProduct => "<#>",
            Similarity::L2 => "<->",
        }
    }
}

impl Source for PgVector {
    fn describe(&mut self) -> Result<SourceInfo> {
        let rel = format!("{}.{}", self.schema, self.table);
        let rel_lit = literal(&rel);
        // Columns and their types.
        let cols = self
            .conn
            .simple_query(&format!(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), t.typname, a.atttypmod \
                 FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
                 WHERE a.attrelid = {rel_lit}::text::regclass AND a.attnum > 0 AND NOT a.attisdropped"
            ))
            .with_context(|| format!("table `{rel}` not found"))?;
        let mut vec_cols: Vec<(String, i32)> = Vec::new();
        for r in &cols.rows {
            if cell_opt(r, 2) == Some("vector") {
                let name = cell_str(r, 0, "attname")?.to_string();
                let typmod = cell_str(r, 3, "atttypmod")?
                    .parse::<i32>()
                    .context("parsing vector atttypmod")?;
                vec_cols.push((name, typmod));
            }
        }
        let (vcol, typmod) = match &self.vec_col {
            Some(c) => vec_cols
                .iter()
                .find(|(n, _)| n == c)
                .cloned()
                .ok_or_else(|| anyhow!("`{c}` is not a vector column of {rel}"))?,
            None => match vec_cols.as_slice() {
                [one] => one.clone(),
                [] => bail!("{rel} has no pgvector `vector` column"),
                many => bail!(
                    "{rel} has several vector columns {:?}; pick one with --vector-column",
                    many.iter().map(|(n, _)| n).collect::<Vec<_>>()
                ),
            },
        };
        self.vec_col = Some(vcol.clone());
        let id = match &self.id_col {
            Some(c) => c.clone(),
            None => {
                let pk = self.conn.simple_query(&format!(
                    "SELECT a.attname FROM pg_index i \
                     JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                     WHERE i.indrelid = {rel_lit}::text::regclass AND i.indisprimary"
                ))?;
                match pk.rows.as_slice() {
                    [one] => cell_str(one, 0, "attname")?.to_string(),
                    [] => bail!("{rel} has no primary key; pass --id-column <unique column>"),
                    _ => {
                        bail!("{rel} has a composite primary key; pass --id-column <unique column>")
                    }
                }
            }
        };
        self.id_type = cols
            .rows
            .iter()
            .find(|r| cell_opt(r, 0) == Some(id.as_str()))
            .and_then(|r| cell_opt(r, 1).map(str::to_string))
            .ok_or_else(|| anyhow!("`{id}` is not a column of {rel}"))?;
        self.id_col = Some(id);
        // Similarity from an index on the vector column.
        let ops = self.conn.simple_query(&format!(
            "SELECT o.opcname FROM pg_index i \
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0] \
             JOIN pg_opclass o ON o.oid = i.indclass[0] \
             WHERE i.indrelid = {rel_lit}::text::regclass AND a.attname = {}::text",
            literal(&vcol)
        ))?;
        let found = ops
            .rows
            .iter()
            .filter_map(|r| cell_opt(r, 0).and_then(opclass_similarity))
            .next();
        let (sim, basis) = match found {
            Some(s) => (s, format!("index operator class on `{vcol}`")),
            None => (
                Similarity::Cosine,
                format!(
                    "default cosine: no vector index on `{vcol}`; set --similarity if your queries use <#> or <->"
                ),
            ),
        };
        self.sim = sim;
        let dims = if typmod > 0 {
            typmod as usize
        } else {
            let qd = self.conn.simple_query(&format!(
                "SELECT vector_dims({}) FROM {} LIMIT 1",
                ident(&vcol),
                self.fq()
            ))?;
            let row = qd.rows.first().ok_or_else(|| {
                anyhow!("{rel}.{vcol} declares no dimension and the table is empty")
            })?;
            cell_str(row, 0, "vector_dims")?
                .parse::<usize>()
                .context("parsing vector_dims")?
        };
        let qc = self
            .conn
            .simple_query(&format!("SELECT count(*) FROM {}", self.fq()))?;
        let crow = qc
            .rows
            .first()
            .ok_or_else(|| anyhow!("count(*) returned no row"))?;
        let count: u64 = cell_str(crow, 0, "count")?
            .parse()
            .context("parsing count(*)")?;
        Ok(SourceInfo {
            kind: "pgvector",
            name: self.table.clone(),
            dims,
            similarity: sim,
            count: Some(count),
            similarity_basis: basis,
        })
    }

    fn page(&mut self, cursor: Option<&str>, limit: usize) -> Result<Page> {
        // Output columns are aliased k/v/j and the ORDER BY names `t.<id>`:
        // an unqualified `ORDER BY "id"` resolves to an output column of the
        // same name first, which here is `id::text`, and a text order breaks
        // the keyset (`10` sorts before `9`) while the WHERE compares numbers.
        let id_name = self
            .id_col
            .as_deref()
            .ok_or_else(|| anyhow!("describe() not called"))?;
        let vc_name = self
            .vec_col
            .as_deref()
            .ok_or_else(|| anyhow!("describe() not called"))?;
        let id = ident(id_name);
        let vc = ident(vc_name);
        let base = format!(
            "SELECT t.{id}::text AS k, t.{vc}::text AS v, row_to_json(t)::text AS j FROM {} t",
            self.fq()
        );
        let sql = match cursor {
            None => format!("{base} ORDER BY t.{id} LIMIT {limit}"),
            Some(c) => format!(
                "{base} WHERE t.{id} > {}::text::{} ORDER BY t.{id} LIMIT {limit}",
                literal(c),
                self.id_type
            ),
        };
        let q = self.conn.simple_query(&sql)?;
        let idc = id_name.to_string();
        let vcn = vc_name.to_string();
        let mut points = Vec::with_capacity(q.rows.len());
        for r in &q.rows {
            let pid = cell_opt(r, 0).ok_or_else(|| anyhow!("a row has a NULL key"))?;
            let Some(vt) = cell_opt(r, 1) else { continue };
            let vector = parse_vector_text(vt)?;
            let row_json = cell_str(r, 2, "j")?;
            let mut payload: Map<String, Value> = match serde_json::from_str(row_json)? {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            payload.remove(&vcn);
            payload.remove(&idc);
            points.push(Point {
                id: pid.to_string(),
                vector,
                payload,
                document: None,
            });
        }
        let next = if q.rows.len() < limit {
            None
        } else {
            q.rows
                .last()
                .and_then(|r| cell_opt(r, 0).map(str::to_string))
        };
        Ok(Page { points, next })
    }

    fn top1(&mut self, qv: &[f32]) -> Result<Option<String>> {
        let id = ident(
            self.id_col
                .as_deref()
                .ok_or_else(|| anyhow!("describe() not called"))?,
        );
        let vc = ident(
            self.vec_col
                .as_deref()
                .ok_or_else(|| anyhow!("describe() not called"))?,
        );
        let sql = format!(
            "SELECT {id}::text FROM {} ORDER BY {vc} {} {}::text::vector LIMIT 1",
            self.fq(),
            self.op(),
            literal(&vector_text(qv))
        );
        // Exact answer for the comparison: an HNSW/IVFFlat index would make
        // the source's own top-1 approximate.
        self.conn.simple_query("BEGIN")?;
        let res = (|| -> Result<Option<String>> {
            self.conn.simple_query(
                "SET LOCAL enable_indexscan = off; SET LOCAL enable_bitmapscan = off",
            )?;
            let q = self.conn.simple_query(&sql)?;
            Ok(q.rows
                .first()
                .and_then(|r| cell_opt(r, 0).map(str::to_string)))
        })();
        if res.is_err() {
            let _ = self.conn.simple_query("ROLLBACK");
        } else {
            self.conn.simple_query("COMMIT")?;
        }
        res
    }
}
