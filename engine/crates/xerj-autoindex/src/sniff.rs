//! Content-based format detection. NEVER trusts file extensions.
//!
//! Order: magic bytes → binary check → text heuristics
//! (json/jsonl → html/xml → logs → sql dump → csv → yaml → txt).

use anyhow::Result;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Jsonl,
    Json,
    Csv,
    Logs,
    Xml,
    Html,
    Yaml,
    /// TOML configuration / project manifest (`Cargo.toml`, `pyproject.toml`,
    /// `rust-toolchain.toml`, `fly.toml`, `wrangler.toml`, …).
    Toml,
    TxtProse,
    TxtLines,
    Pdf,
    /// RFC 5322 / MIME email message (`.eml`, `message/rfc822`): headers parsed
    /// into fields, MIME decoded, and each attachment indexed as its own
    /// document (PDFs routed to the PDF extractor).
    Eml,
    /// mbox mailbox: many RFC 5322 messages in one file, each opened by a
    /// `From <sender> <date>` separator line (Google Takeout, Thunderbird,
    /// Apple Mail, mutt). Split as a STREAM — multi-GB is the normal size — and
    /// each message goes through the same extraction as [`Family::Eml`].
    Mbox,
    Docx,
    /// PowerPoint deck: one record per slide, speaker notes included.
    Pptx,
    /// Excel workbook: one dataset per worksheet, one record per row under
    /// the sheet's header row, typed from the stored cell values.
    Xlsx,
    /// Legacy Excel 97-2003 workbook (`.xls`, BIFF8 inside an OLE2 compound
    /// file): same table model as [`Family::Xlsx`] — one dataset per
    /// worksheet, one record per row under the header row — read through
    /// calamine. Detected by the OLE2 magic plus a `Workbook`/`Book` stream,
    /// never by extension.
    Xls,
    /// Legacy Word 97-2003 document (`.doc`, inside an OLE2 compound file):
    /// the WordDocument stream's prose, recovered through the FIB piece table
    /// (CLX in the 0Table/1Table stream), emitted as section records with the
    /// title taken from SummaryInformation when present. Detected by the OLE2
    /// magic plus a `WordDocument` stream, never by extension.
    Doc,
    /// EPUB e-book: chapters in reading order (spine documents, cut at their
    /// table-of-contents anchors), with the book's metadata and each
    /// chapter's title from the table of contents.
    Epub,
    /// Jupyter notebook (any kernel): one record per Markdown-heading section
    /// of cells, code fenced in the kernel's language, text outputs capped.
    /// Detected by content, before the JSON classifier.
    Ipynb,
    /// Man page (roff man(7) source, often gzipped): one record per `.SH`
    /// section, titled from `.TH`. Detected by content, never extension.
    Man,
    Sqlite,
    SqlDump,
    /// Source code — AST-parsed by the matching tree-sitter grammar.
    Code,
    /// Unity text-serialized asset (scene/prefab/.asset/.mat/.anim/…):
    /// a `%YAML` + `%TAG !u! tag:unity3d.com` multi-document stream.
    UnityYaml,
    /// Unity `.meta` sidecar: plain YAML opening with `fileFormatVersion:`
    /// and carrying the asset `guid` — the join key for everything Unity.
    UnityMeta,
    /// Biovision motion capture: a skeleton HIERARCHY header followed by a
    /// large numeric MOTION block. Indexed as ONE metadata record per file
    /// (joints, frame count, duration) — the motion numbers are never read.
    Bvh,
    /// User-designated existence-only file (`--stub <glob>`): ONE name-card
    /// record, contents never opened. For corpus-specific data blobs the
    /// owner wants referenceable but not parsed — never assigned by
    /// sniffing, only by the CLI flag.
    Stub,
    Binary,
}

impl Family {
    pub fn as_str(&self) -> &'static str {
        match self {
            Family::Jsonl => "jsonl",
            Family::Json => "json",
            Family::Csv => "csv",
            Family::Logs => "logs",
            Family::Xml => "xml",
            Family::Html => "html",
            Family::Yaml => "yaml",
            Family::Toml => "toml",
            Family::TxtProse => "txt-prose",
            Family::TxtLines => "txt-lines",
            Family::Pdf => "pdf",
            Family::Eml => "eml",
            Family::Mbox => "mbox",
            Family::Docx => "docx",
            Family::Pptx => "pptx",
            Family::Xlsx => "xlsx",
            Family::Xls => "xls",
            Family::Doc => "doc",
            Family::Epub => "epub",
            Family::Ipynb => "ipynb",
            Family::Man => "man",
            Family::Sqlite => "sqlite",
            Family::SqlDump => "sqldump",
            Family::Code => "code",
            Family::UnityYaml => "unity",
            Family::UnityMeta => "unity-meta",
            Family::Bvh => "bvh",
            Family::Stub => "stub",
            Family::Binary => "binary",
        }
    }
    /// Document-family formats produce one record per document/section.
    pub fn is_document(&self) -> bool {
        matches!(
            self,
            Family::Pdf
                | Family::Docx
                | Family::Doc
                | Family::Pptx
                | Family::Epub
                | Family::Ipynb
                | Family::Man
                | Family::TxtProse
                | Family::Eml
                | Family::Mbox
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CsvDialect {
    pub delim: u8,
    pub has_header: bool,
    pub decimal_comma: bool,
}

#[derive(Debug, Clone)]
pub struct Sniffed {
    pub family: Family,
    pub gzip: bool,
    /// e.g. "png", "zip", "elf", "unknown" — set when family == Binary.
    pub binary_kind: Option<String>,
    pub csv: Option<CsvDialect>,
    /// "utf-8" or "windows-1252 (lossy)"
    pub encoding: &'static str,
    /// File name of the LOGICAL source (`app.py`), even when the sniffed
    /// content lives elsewhere. Durable preparation reads content-addressed
    /// snapshot blobs (`blobs/00000000`), so an extractor that recovers a
    /// parameter from its content path silently loses the name — that is how
    /// #294 turned every code file into junk. Name-derived decisions after
    /// sniffing must use this, never the content path.
    pub logical_name: Option<std::path::PathBuf>,
}

/// Bytes read for ordinary classification.
const PREFIX: usize = 8192;

/// OLE2 / Compound File Binary header signature (MS-CFB §2.2). Legacy Office
/// (`.doc`/`.xls`/`.ppt`), 1C `.epf`, MSI and others all begin with it.
const OLE2_MAGIC: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";

/// Bytes read when the file already carries GIF magic. A Comment Extension is
/// unbounded by the format, so this is a budget rather than a guarantee: it
/// covers every commented GIF in the measured corpus with room to spare.
///
/// The value is load-bearing, and in the direction that is easy to get
/// backwards. `read_prefix` returns `min(file_size, GIF_PREFIX)`, so the buffer
/// is full exactly when the file is at least this large — and a full buffer is
/// the answer "image" (see the `None` arm of the comment walk). LOWERING the
/// budget therefore admits MORE files, not fewer: at 128 KiB every text file
/// over 128 KiB carrying the header shape is called an image, where at 1 MiB
/// only those over 1 MiB are — **by this path**. Raising it costs a larger read
/// per GIF candidate and narrows that window.
///
/// This budget is not the whole rule, and reading it as such is the mistake to
/// avoid when deciding whether to change it. The arm is `full || canvas`: the
/// canvas disjunct admits text of ANY size, so no value of this constant closes
/// that window. `the_canvas_path_junks_prose_at_any_size_and_the_budget_does_not_bound_it`
/// pins a 3,000-byte prose file called an image at a 1 MiB budget. Pinned by
/// `the_budget_is_the_threshold_it_claims`, which measures this path only.
const GIF_PREFIX: usize = 1 << 20;

fn read_prefix(path: &Path, gzip: bool, n: usize) -> Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(n.min(1 << 20));
    if gzip {
        let mut r = flate2::read::MultiGzDecoder::new(f).take(n as u64);
        r.read_to_end(&mut buf).ok(); // truncated gz prefix is fine for sniffing
    } else {
        let mut r = f.take(n as u64);
        r.read_to_end(&mut buf)?;
    }
    Ok(buf)
}

pub fn sniff(path: &Path) -> Result<Sniffed> {
    sniff_with_name(path, path)
}

/// Classify bytes from `content_path` while retaining the logical filename
/// signals (currently source-code extensions) from `logical_path`.
///
/// Durable preparation uses this to classify an immutable snapshot blob
/// without losing the original name merely because the blob itself is named
/// by an ordinal.
pub fn sniff_with_name(content_path: &Path, logical_path: &Path) -> Result<Sniffed> {
    let head = read_prefix(content_path, false, 8)?;
    let gzip = head.len() >= 2 && head[0] == 0x1f && head[1] == 0x8b;
    let mut prefix = read_prefix(content_path, gzip, PREFIX)?;
    // A GIF's first data block can sit arbitrarily far in — a Comment
    // Extension is a chain of 1..=255-byte sub-blocks with no length bound,
    // and real files carry licence notices of tens of kilobytes. Deciding
    // whether such a file is an image from 8 KiB means deciding it before its
    // structure is visible, and four successive attempts to guess that from
    // bytes inside the window were each refuted for junking real images
    // (#379): a rule keyed on any fixed offset reads unconstrained image data
    // there. So read further for a GIF candidate instead of guessing — the
    // chain's terminator then falls inside the buffer and the decisive check
    // applies. One extra read, only for files already carrying GIF magic.
    if prefix.len() == PREFIX && prefix.len() >= 6 && matches!(&prefix[..6], b"GIF87a" | b"GIF89a")
    {
        prefix = read_prefix(content_path, gzip, GIF_PREFIX)?;
    }
    let mut s = sniff_bytes(&prefix, content_path, logical_path, gzip)?;
    s.gzip = gzip;
    s.logical_name = logical_path.file_name().map(std::path::PathBuf::from);
    // #1984: the sniff prefix is 8 KiB. A dump whose first row statement sits
    // past that — pg_dump writes every CREATE TABLE, then COPY — would
    // otherwise fall through to text, because the prefix is schema only.
    // One extra read, and only when the prefix already looks like DDL and
    // the file continues. The scan stops at the first row statement.
    // #2337: a `.sql` schema file is promoted to Code inside `sniff_bytes`.
    // The same past-the-prefix row scan as #1984 still wins when the rest of
    // the file is a real dump, so a long CREATE TABLE section followed by
    // INSERT/COPY does not stay code.
    if prefix.len() == PREFIX
        && matches!(s.family, Family::TxtLines | Family::TxtProse | Family::Code)
        && prefix_is_schema_ddl(&prefix)
        && file_contains_sql_row_data(content_path, gzip)
    {
        s.family = Family::SqlDump;
    }
    Ok(s)
}

fn sniff_bytes(
    prefix: &[u8],
    content_path: &Path,
    logical_path: &Path,
    gzip: bool,
) -> Result<Sniffed> {
    let mk = |family: Family| Sniffed {
        family,
        gzip: false,
        binary_kind: None,
        csv: None,
        encoding: "utf-8",
        logical_name: None,
    };
    if prefix.is_empty() {
        let mut s = mk(Family::Binary);
        s.binary_kind = Some("empty".into());
        return Ok(s);
    }

    // 1. Magic bytes.
    //
    // %PDF- stays here rather than in MAGIC_TABLE (#403's own fix sketch
    // floated moving it): every MAGIC_TABLE row reports `Family::Binary` +
    // a `binary_kind` string, but %PDF- has to report the distinct
    // `Family::Pdf` the extractor routes on (lib.rs:1229) — widening the
    // shared `MagicRow` type for the one row that needs a different Family
    // is a bigger, riskier change than this bug needs. `pdf_header` gives it
    // the same structural qualifier the table's own rows carry; see its doc
    // comment for what it rejects.
    if prefix.starts_with(b"%PDF-") && pdf_header(prefix) {
        return Ok(mk(Family::Pdf));
    }
    if prefix.starts_with(b"SQLite format 3\0") {
        return Ok(mk(Family::Sqlite));
    }
    if prefix.starts_with(b"PK\x03\x04") {
        // zip container: DOCX/PPTX/XLSX by their main part, EPUB by its
        // `mimetype` member; another known document
        // container is named for what it is, not as an archive
        let mut kind = "zip";
        if !gzip {
            if let Ok(f) = std::fs::File::open(content_path) {
                if let Ok(mut z) = zip::ZipArchive::new(f) {
                    kind = zip_container_kind(&mut z);
                    match kind {
                        "docx" => return Ok(mk(Family::Docx)),
                        "pptx" => return Ok(mk(Family::Pptx)),
                        "xlsx" => return Ok(mk(Family::Xlsx)),
                        "epub" => return Ok(mk(Family::Epub)),
                        _ => {}
                    }
                }
            }
        }
        let mut s = mk(Family::Binary);
        s.binary_kind = Some(kind.into());
        return Ok(s);
    }
    // OLE2 / Compound File Binary (`.doc`, `.xls`, `.ppt`, 1C `.epf`, MSI, …):
    // one 8-byte magic for a whole family of unrelated formats, so — exactly as
    // with the zip container above — the magic alone cannot say which. Open the
    // compound file (bounded: `cfb` reads the header, FAT and directory, never
    // the whole file) and route by the top-level stream names a `Workbook`/
    // `Book` stream is a legacy Excel workbook, a `WordDocument` stream a legacy
    // Word document, anything else an OLE2 blob we name but do not parse. A
    // crafted or truncated container must not be able to panic or hang the
    // sniffer, so `cfb::CompoundFile::open` (which reports malformation as an
    // `io::Err`, not a panic) is the whole mechanism and every error path lands
    // on `Family::Binary` / `"ole2"`.
    if prefix.starts_with(OLE2_MAGIC) {
        if !gzip {
            if let Ok(f) = std::fs::File::open(content_path) {
                match ole2_family(f) {
                    Some(Family::Xls) => return Ok(mk(Family::Xls)),
                    Some(Family::Doc) => return Ok(mk(Family::Doc)),
                    _ => {}
                }
            }
        }
        let mut s = mk(Family::Binary);
        s.binary_kind = Some("ole2".into());
        return Ok(s);
    }
    // Compressed image/audio/model payloads routinely pass the NUL and
    // control-char heuristics below (windows-1252 decodes almost every byte
    // to something printable), and a multi-MB PSD misread as prose turns into
    // thousands of junk records — measured: a 4,194,360-byte printable blob
    // yields 2,048 sections. `for_each_section` streams, so the cost is the
    // record COUNT, not resident bytes. Magic bytes are the reliable signal.
    // `MAGIC_TABLE` and its invariant are documented at the table itself.
    for &(magic, kind, qualify) in MAGIC_TABLE {
        if prefix.starts_with(magic) && qualify(prefix) {
            let mut s = mk(Family::Binary);
            s.binary_kind = Some(kind.into());
            return Ok(s);
        }
    }
    // Truevision TGA has NO magic number — the file opens straight into its
    // 18-byte header — so a raw texture is the one image format that reaches
    // the text heuristics on its own bytes. Its header is nevertheless highly
    // constrained, which is what makes this safe: byte 1 must be 0 or 1 and
    // byte 2 one of six small values, i.e. the second and third bytes of the
    // file must BOTH be control characters, which text is not.
    if looks_like_tga_header(prefix) {
        let mut s = mk(Family::Binary);
        s.binary_kind = Some("tga".into());
        return Ok(s);
    }
    // tar — reached for a `.tgz`/`.tar.gz` too, because `prefix` is already the
    // DECOMPRESSED stream. It would be junked as "unknown" by the NUL ratio
    // below anyway (a tar header is mostly NUL padding); this only names it, so
    // the run can tell the user what to do about it.
    if looks_like_tar_header(prefix) {
        let mut s = mk(Family::Binary);
        s.binary_kind = Some("tar".into());
        return Ok(s);
    }

    // 2. Binary vs text: decode UTF-8, fall back windows-1252.
    let (text, encoding) = decode(prefix);
    let nul = prefix.iter().filter(|&&b| b == 0).count();
    if nul * 10 > prefix.len() {
        let mut s = mk(Family::Binary);
        s.binary_kind = Some("unknown".into());
        return Ok(s);
    }
    // High ratio of control chars (excluding \t \n \r) → binary.
    let ctrl = text
        .chars()
        .filter(|c| (*c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
        .count();
    if ctrl * 10 > text.chars().count().max(1) {
        let mut s = mk(Family::Binary);
        s.binary_kind = Some("unknown".into());
        return Ok(s);
    }
    // NOTE — a "decoded via lossy windows-1252 AND over 30% non-ASCII is
    // pixel soup" guard was here, to catch a raw TGA. It is gone, and must
    // not come back in that form: the windows-1252 fallback is what EVERY
    // legacy 8-bit codepage and every legacy CJK encoding decodes through, so
    // the test was not "is this an image", it was "is this written in a script
    // that is not Latin". Measured through `sniff()` against `ca4d75a` with
    // identical fixtures, it changed windows-1251 Russian, KOI8-R Russian,
    // windows-1253 Greek, windows-1255 Hebrew and windows-1256 Arabic prose
    // from `TxtProse` to `Binary`, and `scan_file` turns `Binary` into
    // "junk: binary content (unknown)" — the file is never indexed and the
    // report says only that something unreadable was skipped.
    //
    // A `looks_like_legacy_cjk` escape hatch was tried and could not carry the
    // weight, for two reasons worth recording so it is not retried:
    //   * single-byte codepages never form valid SHIFT_JIS/GBK/BIG5/EUC_KR
    //     double-byte pairs, so Cyrillic/Greek/Hebrew/Arabic were never
    //     rescued by it at all;
    //   * it required a LOSSLESS trial decode, and `sniff()` only ever sees
    //     `read_prefix(path, gzip, 8192)`. A double-byte character straddling
    //     that cut makes every trial decode report `had_errors`, so the same
    //     Shift-JIS document was text or binary depending on its byte length
    //     — measured `TxtProse` at pad 0 and 2, `Binary` at pad 1 and 3.
    //
    // TGA is now caught by its header above, which is evidence of pixel data
    // rather than evidence of a non-Latin script. Headerless raw payloads
    // (`.raw`, `.bytes`, uncompressed PCM) still classify as text, exactly as
    // they do on `main`. Bounding what a magic-less binary costs is the right
    // fix for that (issue #381 — sectioning already streams, so the unbounded
    // quantity is the record count), not byte statistics that cannot tell a
    // texture from Cyrillic.

    // 2b. Unity text serialization, detected by content (never extension):
    // scenes/prefabs/assets open with `%YAML` and declare the Unity tag
    // namespace; `.meta` sidecars open with `fileFormatVersion:` and carry a
    // `guid:`. Binary-serialized Unity assets fail both checks and fall
    // through to the binary/text heuristics as before.
    {
        let body = text.trim_start_matches('\u{feff}');
        if body.starts_with("%YAML") && body.contains("%TAG !u! tag:unity3d.com") {
            let mut s = mk(Family::UnityYaml);
            s.encoding = encoding;
            return Ok(s);
        }
        let first_line = body.lines().next().unwrap_or("");
        if first_line.starts_with("fileFormatVersion:")
            && body.lines().any(|l| l.starts_with("guid:"))
        {
            let mut s = mk(Family::UnityMeta);
            s.encoding = encoding;
            return Ok(s);
        }
        // A man(7) page: comments and a generator's roff preamble, then
        // `.TH`. Checked before the text heuristics, which would otherwise
        // see the page as txt-lines — or, for sqlite3(1)/psql(1), whose
        // examples hold `INSERT INTO … VALUES`, as a SQL dump.
        // A Jupyter notebook is JSON; without this it reached the generic
        // JSON extractor (one record per cell, a dataset per notebook).
        if crate::extract::ipynb::looks_like_notebook(body) {
            let mut s = mk(Family::Ipynb);
            s.encoding = encoding;
            return Ok(s);
        }
        if crate::extract::man::looks_like_man(body) {
            let mut s = mk(Family::Man);
            s.encoding = encoding;
            return Ok(s);
        }
        // BVH motion capture: `HIERARCHY` opener with a `ROOT <name>` next.
        // Without this the numeric MOTION block classified as txt-lines and
        // indexed millions of meaningless number rows.
        if first_line.trim() == "HIERARCHY"
            && body
                .lines()
                .nth(1)
                .is_some_and(|l| l.trim_start().starts_with("ROOT "))
        {
            let mut s = mk(Family::Bvh);
            s.encoding = encoding;
            return Ok(s);
        }
    }

    // 2c. Source code: a known code extension (or special build/container
    // filename) whose content is text. We only reach here after the binary
    // guards above, so a text `.py`/`.rs`/`.go`/… or `Dockerfile`/`Makefile`/…
    // routes to the code extractor (crate::extract::code). Extension/name is
    // the right signal — code vs prose is not reliably content-sniffable.
    if is_special_code_filename(logical_path)
        || logical_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                // #2732: a Vue/Svelte component opens with `<template>` or `<script>`
                // and used to fall to the XML branch below, whose extractor junked it.
                // `.astro` and `.mdx` can be pure markup/prose docs; promote them
                // to Code only when they carry code blocks (frontmatter / `<script`
                // for Astro; top-level ESM `import`/`export` for MDX).
                let e = ext.to_ascii_lowercase();
                if crate::extract::code::is_code_ext(&e) || matches!(e.as_str(), "vue" | "svelte") {
                    true
                } else if e == "astro" {
                    let trimmed = text.trim_start();
                    trimmed.starts_with("---\n")
                        || trimmed.starts_with("---\r\n")
                        || text.contains("<script")
                } else if e == "mdx" {
                    text.lines().any(|l| {
                        let t = l.trim_start();
                        t.starts_with("import ") || t.starts_with("export ")
                    })
                } else {
                    false
                }
            })
    {
        let mut s = mk(Family::Code);
        s.encoding = encoding;
        return Ok(s);
    }

    // 3. Text heuristics — complete lines only (last line may be truncated).
    let mut lines: Vec<&str> = text.lines().collect();
    if !text.ends_with('\n') && lines.len() > 1 {
        lines.pop();
    }
    let nonblank: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();

    // 2d. Valid TOML (`Cargo.toml`, `pyproject.toml`, `rust-toolchain.toml`,
    // `fly.toml`, `wrangler.toml`, …). Checked before `classify_text` so a
    // TOML file with many commas in feature arrays is never misread as CSV.
    if is_toml_filename(logical_path) && looks_like_toml(&text, &nonblank, prefix.len() == PREFIX) {
        let mut s = mk(Family::Toml);
        s.encoding = encoding;
        return Ok(s);
    }

    let md_named = logical_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_markdown_ext);
    let mut out = mk(classify_text(&text, &nonblank, md_named));
    out.encoding = encoding;
    if out.family == Family::Csv {
        out.csv = sniff_csv_dialect(&nonblank);
        if out.csv.is_none() {
            out.family = txt_kind(&nonblank);
        }
    }
    // A `.md`/`.markdown` document containing Markdown headings or pipe tables
    // (`| col | ... |`) is prose, never bulk `txt-lines` or CSV — keeping it in
    // `body` so graph detectors (`supersedes`, `mdlink`, `pathcite`) run on it.
    if md_named && matches!(out.family, Family::TxtLines | Family::Csv) {
        let has_md_structure = nonblank.iter().any(|l| {
            let t = l.trim_start();
            t.starts_with("# ")
                || t.starts_with("## ")
                || t.starts_with("### ")
                || (t.starts_with('|') && t.contains("---"))
        });
        if has_md_structure {
            out.family = Family::TxtProse;
            out.csv = None;
        }
    }
    // Technical documentation formats (`.rst`, `.adoc`, `.asciidoc`, `.org`,
    // `.tex`) carrying section headings stay `TxtProse` — never bulk
    // `txt-lines` or CSV — so heading-aware section extraction runs on them.
    if matches!(out.family, Family::TxtLines | Family::Csv) {
        if let Some(kind) = tech_doc_ext(logical_path) {
            if has_tech_doc_headings(kind, &lines) {
                out.family = Family::TxtProse;
                out.csv = None;
            }
        }
    }
    // #2337: `.sql` is not a tree-sitter extension. Claiming it before this
    // point would mark every dump as code and the row extractor would never
    // run. A file that survived the dump test is schema, a migration, or a
    // routine — source, indexed as code. Also rescue short semicolon-terminated
    // SQL migrations that the `;`-delimiter CSV sniffer otherwise claims.
    if is_sql_filename(logical_path)
        && matches!(
            out.family,
            Family::TxtLines | Family::TxtProse | Family::Csv
        )
    {
        out.family = Family::Code;
        out.csv = None;
    }
    // #2740: an HTML partial or a server/JS template opens with `<` and has
    // closing tags, so the content check calls it XML, and the XML extractor
    // junks it at the first `<%`, `&&` or unclosed `<br>`, losing the text
    // after it. The name settles it, as it does for `.sql` above. Only an XML
    // verdict is replaced: a full page stays HTML, and a template that reads
    // as anything else keeps that family.
    if out.family == Family::Xml {
        if let Some(family) = markup_template_family(logical_path, &nonblank) {
            out.family = family;
        }
    }
    Ok(out)
}

/// #2740: the family for a name that is never standalone XML. `.html` and
/// `.htm` are HTML, read by its tolerant tokenizer. A template is text, so the
/// code inside `<% %>`, `{{ }}` and `{% %}` stays searchable. `.vue` and
/// `.svelte` are not here: #2732 tracks them as code. A trailing `.gz` is
/// looked through, as [`is_sql_filename`] does, since the sniff reads the
/// decompressed bytes.
fn markup_template_family(path: &Path, nonblank: &[&str]) -> Option<Family> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".gz").unwrap_or(&name);
    let (_, ext) = name.rsplit_once('.')?;
    match ext {
        "html" | "htm" => Some(Family::Html),
        "hbs" | "handlebars" | "mustache" | "ejs" | "erb" | "jsp" | "aspx" | "cshtml" | "razor"
        | "twig" | "jinja" | "jinja2" | "j2" | "njk" | "liquid" | "astro" | "marko" | "riot" => {
            Some(txt_kind(nonblank))
        }
        _ => None,
    }
}

/// `.sql` and common SQL dialect extensions (`.pgsql`, `.psql`, `.plsql`,
/// `.tsql`, `.ddl`, `.dml`, `.cql`), or their gzipped `.gz` forms.
/// Case-insensitive. The dump-vs-source decision is content; this only says
/// the name is SQL.
pub(crate) fn is_sql_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let bytes = name.as_bytes();
    let trimmed = if ends_with_ascii_ignore(bytes, b".gz") {
        &bytes[..bytes.len() - 3]
    } else {
        bytes
    };
    const SQL_EXTS: &[&[u8]] = &[
        b".sql", b".pgsql", b".psql", b".plsql", b".tsql", b".ddl", b".dml", b".cql",
    ];
    SQL_EXTS
        .iter()
        .any(|ext| ends_with_ascii_ignore(trimmed, ext))
}

/// Extensionless or special build/container filenames that are source code when
/// their content is text. Checked only after binary guards in `sniff_bytes`.
pub(crate) fn is_special_code_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if matches!(
        name,
        "BUILD" | "BUILD.bazel" | "WORKSPACE" | "WORKSPACE.bazel"
    ) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "dockerfile" | "containerfile" | "makefile" | "gnumakefile" | "justfile" | "cmakelists.txt"
    ) {
        return true;
    }
    for prefix in ["dockerfile.", "containerfile."] {
        if let Some(suffix) = lower.strip_prefix(prefix) {
            if !suffix.is_empty()
                && !matches!(suffix, "md" | "markdown" | "rst" | "adoc" | "org" | "tex")
            {
                return true;
            }
        }
    }
    false
}

fn is_toml_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let bytes = name.as_bytes();
    ends_with_ascii_ignore(bytes, b".toml") || ends_with_ascii_ignore(bytes, b".toml.gz")
}

/// Content validation for `.toml` files.
///
/// When the whole file fits in the sniff prefix (`!truncated`), require a full
/// `toml::Table` parse so misnamed prose/JSON/binary text falls through cleanly.
/// When the file was truncated at the 8 KiB prefix boundary, accept either a
/// valid parse or clear TOML structure (`[table]` headers / `key = value` lines).
fn looks_like_toml(text: &str, nonblank: &[&str], truncated: bool) -> bool {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    if clean.trim().is_empty() {
        return false;
    }
    if toml::from_str::<toml::Table>(clean).is_ok() {
        return true;
    }
    if !truncated {
        return false;
    }
    let mut table_headers = 0usize;
    let mut assignments = 0usize;
    for line in nonblank {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') && t.len() >= 3 {
            table_headers += 1;
        } else if let Some((k, v)) = t.split_once('=') {
            let k = k.trim();
            if !k.is_empty()
                && !v.trim().is_empty()
                && k.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '"' | '\''))
            {
                assignments += 1;
            }
        }
    }
    assignments >= 2 || (table_headers >= 1 && assignments >= 1)
}

fn tech_doc_ext(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".gz").unwrap_or(&name);
    let (_, ext) = name.rsplit_once('.')?;
    match ext {
        "rst" => Some("rst"),
        "adoc" | "asciidoc" => Some("adoc"),
        "org" => Some("org"),
        "tex" => Some("tex"),
        _ => None,
    }
}

fn is_rst_adornment_line(line: &str) -> bool {
    let t = line.trim_end();
    if t.len() < 3 || t.starts_with([' ', '\t']) {
        return false;
    }
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(
        first,
        '=' | '-' | '~' | '^' | '"' | '+' | '#' | '*' | '`' | '\'' | ':' | '.' | '_'
    ) && chars.all(|c| c == first)
}

fn has_tech_doc_headings(kind: &str, lines: &[&str]) -> bool {
    match kind {
        "rst" => lines.windows(2).any(|w| {
            let title = w[0].trim();
            !title.is_empty()
                && !w[0].starts_with([' ', '\t'])
                && !title.starts_with(".. ")
                && !is_rst_adornment_line(w[0])
                && is_rst_adornment_line(w[1])
                && w[1].trim_end().len() + 2 >= title.chars().count()
        }),
        "adoc" => lines.iter().any(|l| {
            let level = l.bytes().take_while(|&b| b == b'=').count();
            (1..=6).contains(&level)
                && l[level..].starts_with([' ', '\t'])
                && !l[level..].trim().is_empty()
        }),
        "org" => lines.iter().any(|l| {
            let level = l.bytes().take_while(|&b| b == b'*').count();
            (1..=6).contains(&level)
                && l[level..].starts_with([' ', '\t'])
                && !l[level..].trim().is_empty()
        }),
        "tex" => lines.iter().any(|l| {
            let t = l.trim_start();
            !t.starts_with('%')
                && [
                    "\\part",
                    "\\chapter",
                    "\\section",
                    "\\subsection",
                    "\\subsubsection",
                    "\\paragraph",
                ]
                .iter()
                .any(|cmd| {
                    t.strip_prefix(cmd).is_some_and(|rest| {
                        let rest = rest.strip_prefix('*').unwrap_or(rest);
                        rest.starts_with('{') || rest.starts_with('[')
                    })
                })
        }),
        _ => false,
    }
}

fn ends_with_ascii_ignore(name: &[u8], suffix: &[u8]) -> bool {
    name.len() >= suffix.len()
        && name[name.len() - suffix.len()..]
            .iter()
            .zip(suffix)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

/// The label for the last-resort decode. Every byte maps to *something* in
/// windows-1252, so this never fails and therefore carries no evidence that
/// the bytes are text — the binary heuristics key off this exact string.
pub const WINDOWS_1252_LOSSY: &str = "windows-1252 (lossy)";

/// A magic-byte row: the signature, the `binary_kind` it reports, and the
/// structural check that has to pass before the signature is believed.
type MagicRow = (&'static [u8], &'static str, fn(&[u8]) -> bool);

/// Media/container signatures, tried in order before any text heuristic.
///
/// THE INVARIANT, and the reason this table is a named constant rather than a
/// literal inside `sniff_bytes`: **a signature whose bytes are all printable
/// ASCII MUST carry a qualifier**, because "starts with these letters" is also
/// true of ordinary text. A CSV whose first column header is `ID3` or `BMW`,
/// prose whose first word is `RIFF`, `OggS`, `fLaC`, `8BPS` or `Kaydara FBX
/// Binary`, and a note opening `GIF89a is the version string…` were each junked
/// as media by an unqualified row (measured — see the tests below). The rows
/// that use `accept` are exactly the ones carrying a byte text cannot contain:
/// `\x89PNG`, `\xff\xd8\xff`, `\x7fELF`, `\x00\x00\x01\x00`, the NUL in
/// `II*\x00` / `MM\x00*`, and the `\x01` in the EXR magic.
///
/// `GIF8` and `BM` were the last two exceptions — printable ASCII taken on
/// faith, so a `cars.csv` opening `BMW,model,year` was reported as an image and
/// never indexed (#379/#380, the same defect filed twice). The invariant is now
/// enforced by walking these rows in
/// `printable_magic_tests::every_printable_signature_carries_a_qualifier`, so
/// the next row added in violation of it fails a test instead of a code review.
///
/// Qualifying a magic number is the rule Lucene applies to its own containers:
/// `CodecUtil.checkHeader`
/// (`lucene/core/src/java/org/apache/lucene/codecs/CodecUtil.java:183-201`,
/// Apache-2.0) matches `CODEC_MAGIC` and then hands straight to
/// `checkHeaderNoMagic` (`CodecUtil.java:202-246`), which refuses the file
/// unless the codec name AND a version inside an accepted range follow — the
/// magic alone is never taken as proof. Adapted, not copied: Lucene is
/// validating files it wrote itself, this is declining to delete somebody
/// else's prose.
const MAGIC_TABLE: &[MagicRow] = &[
    (b"\x89PNG", "png", accept),
    (b"GIF8", "gif", gif_screen_descriptor),
    (b"\xff\xd8\xff", "jpeg", accept),
    (b"\x7fELF", "elf", accept),
    (b"BM", "bmp", bmp_file_header),
    (b"\x00\x00\x01\x00", "ico", accept),
    (b"8BPS", "psd", psd_version),
    (b"II*\x00", "tiff", accept),
    (b"MM\x00*", "tiff", accept),
    (b"RIFF", "riff", riff_form),
    (b"OggS", "ogg", ogg_page),
    (b"fLaC", "flac", flac_metadata_block),
    (b"ID3", "mp3", id3v2_header),
    (b"Kaydara FBX Binary", "fbx", fbx_header),
    (b"\x76\x2f\x31\x01", "exr", accept),
    // Archives. None is ever opened — see `archive_advice` — but naming the
    // kind is what lets the run say "extract it first" instead of "binary
    // content (unknown)" about the one file a Google Takeout download consists
    // of. Each signature carries a byte text cannot contain (0xBC/0xAF + 0x1C,
    // 0x1A + 0x07, 0xFD + NUL), so `accept` is within the invariant above.
    (b"7z\xbc\xaf\x27\x1c", "7z", accept),
    (b"Rar!\x1a\x07", "rar", accept),
    (b"\xfd7zXZ\x00", "xz", accept),
    // Data-science containers. Never opened: reading Parquet, Arrow or HDF5
    // takes a large format library, and a pickle runs code when loaded. Naming
    // the kind lets the run say how to make the file indexable
    // (`unsupported_data_advice`) instead of "binary content (unknown)".
    // `ARROW1\0\0`, `\x93NUMPY`, `\x89HDF\r\n\x1a\n` carry a byte text cannot
    // contain; `PAR1` and the pickle opcode are qualified.
    (b"PAR1", "parquet", parquet_page_header),
    (b"ARROW1\x00\x00", "arrow", accept),
    (b"\x93NUMPY", "npy", accept),
    (b"\x89HDF\r\n\x1a\n", "hdf5", accept),
    (b"\x80", "pickle", pickle_protocol),
];

/// Parquet: `PAR1` is four printable letters, so the file's first page header
/// has to follow it — a Thrift compact struct whose first two fields are i32s,
/// each introduced by the byte `0x15` (field delta 1, type i32), with a
/// one-byte varint between them. `0x15` is a control byte prose does not
/// contain. Measured on files written by pyarrow (snappy, zstd and
/// uncompressed) and by Chroma.
fn parquet_page_header(prefix: &[u8]) -> bool {
    prefix.len() >= 7 && prefix[4] == 0x15 && prefix[6] == 0x15
}

/// Python pickle, protocols 2-5: the PROTO opcode `0x80` and its version byte;
/// protocols 4 and 5 then open a FRAME (`0x95`). `0x80` cannot start UTF-8
/// text, and a version byte of 2-5 is a control character in any single-byte
/// encoding (a cp1252 note opening with `€` is followed by a printable byte).
/// Protocols 0 and 1 have no header at all and are not recognized.
fn pickle_protocol(prefix: &[u8]) -> bool {
    prefix.len() >= 3 && (2..=5).contains(&prefix[1]) && (prefix[1] < 4 || prefix[2] == 0x95)
}

/// Magic-byte signature taken as sufficient on its own.
///
/// Every caller is a signature containing a byte text cannot contain
/// (`\x89PNG`, `\xff\xd8\xff`, `\x7fELF`, `\x00\x00\x01\x00`, the NUL in
/// `II*\x00` / `MM\x00*`, the `\x01` in the EXR magic) — that byte, not this
/// function, is what makes the match evidence. A signature made only of
/// printable ASCII must NOT be routed here; give it a structural qualifier, as
/// `GIF8` and `BM` now have (#379/#380). Do not read this function as a proof
/// that its callers are safe; it is only a statement that no *further* check is
/// performed.
fn accept(_prefix: &[u8]) -> bool {
    true
}

/// GIF: `GIF8` on its own is four printable letters, so a note opening "GIF89a
/// is the header format used by the GIF image standard" was classified as an
/// image and junked by `scan_file` as "binary content (gif)" (#379/#380).
///
/// Widening the signature to the full six-byte version stamp is NOT enough on
/// its own — that same sentence supplies `GIF89a` — and neither is adding the
/// canvas dimensions, because " i"/"s " are perfectly good non-zero u16s. The
/// qualifier has to reach the fields the spec pins to a fixed value.
///
/// GIF89a spec §17-19: the 6-byte Header (`GIF87a` or `GIF89a`) is followed by
/// the 7-byte Logical Screen Descriptor — canvas width and height
/// (little-endian, and an image has both), a packed field whose top bit is the
/// Global Colour Table flag and whose low three bits size that table, a
/// Background Colour Index, and a Pixel Aspect Ratio. Then comes the Global
/// Colour Table itself, `3 * 2^(N+1)` bytes, and after it the first block of
/// the data stream. The table is at most 768 bytes, so that first block starts
/// at offset 781 at the very latest and is always inside the 8 KiB
/// `read_prefix` buffer.
///
/// That first block is the discriminator. The spec admits exactly three
/// introducers there — `0x21` Extension, `0x2C` Image Descriptor, `0x3B`
/// Trailer — but the introducer ALONE is not enough, and this is worth
/// spelling out because it is what the first attempt at this fix used: all
/// three bytes are printable (`!`, `,`, `;`), so "GIF89a header, the six bytes
/// at the front of every GIF file" puts a comma exactly there and is junked all
/// over again. Measured, along with "GIF89a images! …" and "GIF87a format; …".
/// So the block is decoded one step further, into fields prose cannot supply:
///
///   * after `0x21`, the extension label. The spec defines four — Plain Text
///     `0x01`, Graphic Control `0xF9`, Comment `0xFE`, Application `0xFF` —
///     three unprintable and the fourth a control character. Three of them also
///     pin the first sub-block size; Comment does not, so its chain is walked.
///     A chain that outruns the read budget is settled on how it ran out:
///     a full buffer means a megabyte of chain held together, a short one means
///     the file ended mid-chain.
///   * after `0x2C`, a 9-byte Image Descriptor. The frame must be non-empty and
///     must fit inside the canvas declared two fields earlier, which four
///     little-endian u16s of prose do not.
///
/// A bare `0x3B` is refused: that is a GIF containing no image at all, it
/// appears in no corpus measured, and it carries no pixel data to junk.
///
/// The fields this check does NOT use are as important, because round 1 of
/// #379 used them and they were wrong. Requiring the Pixel Aspect Ratio and
/// the Background Colour Index to be zero looks safe — satisfying them takes
/// NUL bytes, and prose has no NULs — but it refuses REAL GIFs. Swept over
/// every distinct GIF on the build machine (147 files deduped by content hash,
/// 51 B to 17.6 MB): the rule below accepts 147/147; the aspect/background rule
/// refused 4, among them this repository's own `docs/media/demo.gif`, whose
/// aspect byte is 49 — the spec's encoding of a 1:1 pixel ratio, since
/// `(49 + 15) / 64 = 1.0`.
///
/// Falling through to the text heuristics is not a safety net, and the honest
/// version of that claim is narrower than "it still classifies binary". All 4
/// refused GIFs do still reach `Family::Binary` here, but as `unknown` rather
/// than `gif`, and only because their first 8 KiB decodes above the 10%
/// control-character threshold — by 0.14 to 1.5 percentage points. Two other
/// GIFs in the same 147 sit BELOW it, at 9.39% and 9.78%, and would be
/// sectioned into prose records outright if they were refused. Whether a real
/// image survives therefore turns on the entropy of its first 8 KiB, which no
/// qualifier controls. Pinned by
/// `real_gif_shapes_the_aspect_ratio_rule_refused`.
fn gif_screen_descriptor(prefix: &[u8]) -> bool {
    if prefix.len() < 13 || !matches!(&prefix[..6], b"GIF87a" | b"GIF89a") {
        return false;
    }
    let canvas_width = u16::from_le_bytes([prefix[6], prefix[7]]);
    let canvas_height = u16::from_le_bytes([prefix[8], prefix[9]]);
    if canvas_width == 0 || canvas_height == 0 {
        return false;
    }
    let packed = prefix[10];
    // `3 * 2^(N+1)`, N being the low three bits: 6 bytes at N=0, 768 at N=7.
    let color_table = if packed & 0x80 != 0 {
        3 * (1usize << ((packed & 0x07) + 1))
    } else {
        0
    };
    // Background Colour Index (11) and Pixel Aspect Ratio (12) are skipped on
    // purpose — see above, real encoders put non-zero bytes in both.
    let block = 13 + color_table;
    match prefix.get(block) {
        // Extension. The label alone is not a discriminator: `decode()` falls
        // back to windows-1252 (see `decode`, below), where 0xF9/0xFE/0xFF are
        // ordinary latin-1 letters, so `"GIF89a fichie!" + 0xF9 + French prose`
        // satisfied the label check and was junked as an image. The spec pins
        // the FIRST sub-block size for three of the four labels, and all three
        // sizes are non-printable.
        Some(0x21) => match (prefix.get(block + 1), prefix.get(block + 2)) {
            (Some(0x01), Some(12)) => true, // Plain Text: 12-byte block
            (Some(0xf9), Some(4)) => true,  // Graphic Control: 4-byte block
            (Some(0xff), Some(11)) => true, // Application: 11-byte block
            // Comment sizes are genuinely variable (1..=255 per sub-block), so
            // there is no fixed byte to pin. Walk the sub-block chain instead:
            // a real Comment terminates with a 0x00 and is followed by another
            // introducer. Prose has to land that whole structure, not one byte.
            //
            // A zero FIRST size is the empty comment `21 FE 00`, which giflib
            // writes for `EGifPutExtensionLeader(0xFE)` + `EGifPutExtensionTrailer`
            // and which every decoder here accepts. It used to fall to `_ =>
            // false`, which refused all six such files in the corpus even
            // though every one of them decodes in both Pillow and giflib.
            // The NUL is the evidence: it sits at a derived offset, and
            // prose has no NUL to put there — so nothing further is checked,
            // and in particular the byte AFTER it is not, because giflib emits
            // its zero-length sub-block and its trailer as `21 FE 00 00`.
            (Some(0xfe), Some(0)) => true,
            (Some(0xfe), Some(_)) => {
                // Walk the sub-block chain. Two outcomes are decisive and one
                // is not, and conflating them is what broke real GIFs: a
                // comment longer than the 8 KiB prefix simply cannot be walked
                // to its end here, and "I ran out of buffer" is not evidence
                // of text.
                let mut at = block + 2;
                loop {
                    match prefix.get(at) {
                        // Terminated inside the prefix: decisive. A real
                        // comment is followed by another block. `None` means
                        // the terminator is the last byte we hold, which is
                        // the prefix edge, not a malformed file.
                        Some(0) => {
                            return matches!(prefix.get(at + 1), None | Some(0x21 | 0x2c | 0x3b));
                        }
                        Some(&len) => at += 1 + usize::from(len),
                        // Ran out of bytes, and the answer turns on WHY.
                        //
                        // Be clear about what the walk proves, because the
                        // obvious reading is backwards. Its only stop condition
                        // is a NUL landing on a hop; every other byte 1..=255 is
                        // a legal sub-block size. So "the chain survived" means
                        // "no NUL landed on a hop" and nothing else. Text has no
                        // NULs, so text survives with probability 1. Measured
                        // precisely: 0 of the 265 corpus text negatives contain
                        // a NUL anywhere, so no walk over any of them can
                        // terminate — which is the property this needs. (Only
                        // 10 of the 265 actually reach the walk; the rest fail
                        // the header gate first. An earlier draft said "265 of
                        // 265 walk a full megabyte", which overstated what was
                        // exercised even though the conclusion holds.) High-entropy
                        // binary is what the walk rejects: 0 of 200 uniform
                        // random megabytes survive, matching
                        // (255/256)^(2^20/128.5) = 1.4e-14. It is not even much
                        // of a walk — hops average 59 bytes in a prose fixture
                        // and 256 in a real commented GIF, so it inspects 1.7%
                        // and 0.4% of the buffer respectively.
                        //
                        // The discriminating is therefore done by the header
                        // gate above, not here: `0x21` at `block` and `0xFE`
                        // at `block + 1`, where `block = 13 + gct` and `gct` is
                        // 0 without a Global Colour Table — so the pair sits at
                        // one of 13, 19, 25, 37, 61, 109, 205, 397 or 781, NOT
                        // at a fixed offset. What the gate rests on is not that
                        // text lacks 0xFE — 43 of the 265 corpus text negatives
                        // contain one somewhere — but that text does not carry
                        // 0x21 followed by 0xFE at one of those nine computed
                        // offsets. An earlier version of this sentence said
                        // "0xFE is neither ASCII nor valid UTF-8, which is the
                        // part ordinary text lacks", which is the kind of
                        // unmeasured universal this comment block exists to
                        // stop, written into the sentence explaining the gate.
                        // Verified on disk — the same 1 MiB French-prose file
                        // with 0x7E in that slot stays TxtProse and with 0xFE
                        // becomes binary/gif. All this arm decides is how much
                        // text has to accumulate behind that gate before it is
                        // admitted — so on THIS path the budget is the rule and
                        // the chain is not. Not on the other one: the canvas
                        // disjunct below is ungated by size, as the paragraph
                        // twenty-five lines down already says.
                        //
                        // Given that, a FULL buffer answers image. A SHORT one
                        // asks the canvas rule from round 4.
                        //
                        // Be exact about which files that rule sees, because an
                        // earlier version of this comment was not. It said the
                        // short-buffer arm only judges TRUNCATED files, on the
                        // reasoning that a complete GIF terminates its comment.
                        // The half about GIFs is true; the half about the
                        // population is false, and the file says why thirty
                        // lines up: the walk stops only on a NUL, and text has
                        // none, so ANY text file that clears the header gate
                        // runs its chain to EOF and lands here — at 3 KB as
                        // readily as at 3 MB. It is then called an image
                        // whenever `prefix[7]` or `prefix[9]` is a byte below
                        // 0x20 other than \t, \n or \r — 29 values, not "a
                        // control byte": DEL (0x7F) and the C1 range do not
                        // trigger it. Measured: the same prose
                        // with 0x0B, 0x0C or 0x1B at offset 7 is Binary at
                        // 3,000 / 20,000 / 600,000 bytes, and with 0x0A stays
                        // TxtProse at all three.
                        //
                        // So there are two independent paths to "image" and
                        // only one of them is size-gated. The cost stated below
                        // as "10 corpus text files above the budget" is the
                        // full-buffer path's cost alone; the canvas path adds
                        // prose with a control byte in a canvas high slot, at
                        // any size, and no corpus file exercises it. Two
                        // explanations for that have now been wrong, so this
                        // one states only what was counted and stops.
                        //
                        // Of the 264 GIF-magic text negatives, ZERO carry 0x0A
                        // at offset 7 or 9, and zero carry any byte below 0x20
                        // there. The distribution is 'b' x194 / 'e' x26 at
                        // offset 7 and 'd' x180 / 't' x26 at offset 9, and 180
                        // of the files carry the literal bytes `abcd` at 6..9 —
                        // because the generators splice `filler = a,b,c,d,…`
                        // straight after the magic — build_text.py:199 for 140
                        // of them, the same line duplicated at build_text2.py:62
                        // and :72 for the other 40. So the
                        // frequencies are the builder's alphabet, NOT "ordinary
                        // prose" as an earlier version of this comment claimed,
                        // and certainly not a property of English: the corpus
                        // deliberately includes Spanish, French, Russian,
                        // Chinese, Greek, Hebrew and Arabic negatives.
                        //
                        // Every one of these files was generated by
                        // build_text.py / build_text2.py, so the builder chose
                        // what follows the magic. (An earlier draft added
                        // "nothing in real prose opens with GIF magic" here.
                        // That is not among what was counted, and this file
                        // elsewhere rests on the opposite: the block-introducer
                        // arm exists because `"GIF89a header, the six bytes at
                        // the front of every GIF file"` is real prose that does.)
                        // No fixture family was ever
                        // built to put a control byte at 7 or 9, so the corpus
                        // has no power to see this path. That is a fact about
                        // its construction, and there is no further mechanism
                        // to infer.
                        //
                        // That composition is measured against the budget test
                        // alone, not assumed. Identical on every set that
                        // matters and strictly better on one:
                        //
                        //   71 round-5 GIFs           71 Binary   both
                        //   674 corpus images        674 Binary   both
                        //   265 text negatives       257 text     both
                        //   265 inflated past budget  18 Binary   both
                        //   13 corpus GIFs cut @8192  13 Binary   vs 2
                        //
                        // The last row is the reason to keep it: without the
                        // canvas fallback 11 of 13 truncated real images go to
                        // the prose extractor. A file mid-copy in a watched
                        // directory is that shape, and `sniff` runs on live
                        // paths (lib.rs:1151, 4258). That is a real gain, paid
                        // for with a text cost that has no size floor — the
                        // trade, stated whole rather than at its flattering
                        // end.
                        //
                        // Answering image unconditionally on a short buffer
                        // instead (round 2's rejected `true`) junks 10 corpus
                        // text files — windows-1252 prose carrying `þ` in that
                        // slot — so the full-buffer half stays as it is. Pinned
                        // by `a_truncated_gif_is_called_an_image_and_that_is_the_trade`,
                        // which now asserts Binary.
                        None => {
                            return prefix.len() >= GIF_PREFIX
                                || canvas_dimension_text_cannot_write(prefix)
                        }
                    }
                }
            }
            _ => false,
        },
        Some(0x2c) => {
            // Image Descriptor: 8 bytes of geometry, then its own packed byte.
            let Some(desc) = prefix.get(block + 1..block + 10) else {
                return false;
            };
            let left = u32::from(u16::from_le_bytes([desc[0], desc[1]]));
            let top = u32::from(u16::from_le_bytes([desc[2], desc[3]]));
            let width = u32::from(u16::from_le_bytes([desc[4], desc[5]]));
            let height = u32::from(u16::from_le_bytes([desc[6], desc[7]]));
            if width == 0
                || height == 0
                || left + width > u32::from(canvas_width)
                || top + height > u32::from(canvas_height)
            {
                return false;
            }
            // Geometry alone is satisfiable by all-ASCII input. For any such
            // input `packed & 0x80` is clear, so `block` is always 13, and a
            // ',' at offset 13 followed by four little-endian u16s whose HIGH
            // bytes (15, 17, 19, 21) are spaces clears every bound above.
            // Decode one field further, to the LZW minimum code size that
            // opens the image data. A GIF palette holds at most 256 entries, so
            // this field is bits-per-pixel and cannot exceed 8 — codes grow to
            // 12 bits during compression, but the MINIMUM code size is 2..=8.
            // Round 2 wrote 2..=12, and that width is what let text back
            // through: 9, 10, 11 and 12 are exactly TAB, LF, VT and FF, so an
            // ordinary line break at the derived offset satisfied it. Measured,
            // every real image-descriptor-first GIF on the build machine
            // carries 8 here across palettes of 2 to 256 entries, while the
            // CP1252 and ASCII counterexamples carry 9 or 10.
            let has_local_table = desc[8] & 0x80 != 0;
            // A frame needs a palette: its own Local Colour Table, or the
            // Global one. With neither there is nothing to decode pixels
            // against, so such a file is not a GIF at all. This is what
            // separates prose whose byte at the LZW position happens to be a
            // control character — the CSV counterexample carries `\n` (10),
            // which is inside the old 2..=12 range and cleared the check
            // below on its own.
            if !has_local_table && packed & 0x80 == 0 {
                return false;
            }
            let local_table = if has_local_table {
                3 * (1usize << ((desc[8] & 0x07) + 1))
            } else {
                0
            };
            matches!(prefix.get(block + 10 + local_table), Some(2..=8))
        }
        _ => false,
    }
}

// A Comment sub-block chain that outruns the read budget is decided by the
// chain itself: see the `None` arm above. This is the fifth attempt at that
// decision and the first that does not invent a discriminator, so the four
// refused rules are recorded here to stop a sixth from re-deriving one.
// Measurements are against a 939-file ground-truth corpus (674 images / 265
// text files, every image decode-checked twice — Pillow `open`+`load` and
// giflib `DGifOpenFileName`+`DGifSlurp`), plus 138 later counterexamples built
// specifically to break whichever rule was current.
//
//   * `false` ("inconclusive means text", round 2): refuses all 92 corpus
//     images that open on an outrunning comment; 88 become 3,063 prose records.
//   * `seen > 1 && every size seen is 0xFF` (round 3), on the reasoning that
//     encoders pack long comments maximally. They do not. giflib's streaming
//     `EGifPutExtensionBlock` writes ONE sub-block per call at whatever length
//     the caller passed, so chains of 1, 2, 16, 32, 64, 100, 120, 127, 128,
//     192, 200 and 250..=254 are ordinary encoder output; ImageMagick writes
//     200/199/199…, and the eight real commented GIFs on the build machine
//     (GIMP, ezgif.com, ajaxload.info) carry 17, 26, 45 and 49 and not one 255.
//     Refuses 37 of the 92.
//   * the canvas high bytes at offsets 7 and 9 (round 4), on the reasoning
//     that printable text can only declare a dimension >= 0x2000. True, and
//     still a guess about the file rather than a reading of it: it refuses any
//     real image whose canvas high byte is printable. 30 decodable GIFs
//     regress to `TxtProse` and 37,450 junk records, and the corpus could not
//     see it because its canvas high bytes are all 0..8 and 11.
//   * the Global Colour Table flag (`packed & 0x80`), the other LSD field that
//     looks unforgeable: it is not. A windows-1252 accented letter at offset 10
//     sets it, which is how the corpus's own `gctflag_*` fixtures were built —
//     8 of them are junked as images by that rule.
//
// The lesson each of those shares is that a property of the files at hand was
// written down as a property of the format. The budget test is not that: a
// full buffer means a megabyte of sub-block chain was actually traversed.
//
// HISTORICAL, and left here because the mistake is instructive. For four
// commits (a182317, 0e5d740, d778f70, cf60b65) the short-buffer answer was
// plain `prefix.len() >= GIF_PREFIX`, and
// this paragraph recorded its cost in the present tense: truncated GIFs, plain
// and gzipped alike, going to the prose extractor — 7 of 7 plain cuts, after an
// earlier draft had wrongly narrowed it to `.gif.gz` only. All true then.
//
// It stopped being true when the canvas fallback came back, and the arm now
// says so. The paragraph nonetheless survived four commits and six reviews
// still asserting the opposite of the code twenty lines above it — which is
// the very failure it was written to warn about, one document later, in the
// document doing the warning.
//
// A previous version of THIS paragraph then made the same class of mistake
// while correcting it. It offered "13 of 13 curated cuts and 60 of 60
// real-corpus cuts at 300 KB / 700 KB / 1,048,575 B are Binary" as proof that
// the canvas fallback is what obsoleted the old rule. The cuts are Binary, but
// the canvas fallback decides NONE of them: at those three sizes the comment
// chain still terminates inside the buffer, so the walk never reaches the
// `None` arm at all and an earlier arm answers. Measured over the 674-image
// corpus, counting how many cuts reach the `None` arm and how many of those
// the canvas disjunct then decides:
//
//     cut        files >= cut   reach `None` arm   canvas-decided
//     8,192               249                 90               90
//     300,000              83                  0                0
//     700,000              61                  0                0
//     1,048,575            53                  0                0
//
// So the real "13 of 13" figure is an 8 KiB measurement, quoted against three
// sizes where the mechanism it names is inert. The canvas disjunct is
// load-bearing — at 8,192 it decides all 90 — but not there.

fn canvas_dimension_text_cannot_write(prefix: &[u8]) -> bool {
    // `prefix[..13]` is guaranteed by the length check in the only caller.
    let high_byte_is_binary = |hi: u8| hi < 0x20 && !matches!(hi, b'\t' | b'\n' | b'\r');
    high_byte_is_binary(prefix[7]) || high_byte_is_binary(prefix[9])
}

/// Windows bitmap: `BM`, then a 14-byte BITMAPFILEHEADER, then a DIB header
/// that opens with its own size.
///
/// The discriminator is the DIB header size and the two fields immediately
/// behind it. Every DIB header ever defined is between 12 (BITMAPCOREHEADER)
/// and 124 (BITMAPV5HEADER) bytes, so its little-endian u32 puts three NUL
/// bytes at offsets 15..18, where `BMW,model,year` puts `ar\n`. Colour planes
/// is then fixed at 1 by every variant of the header, which pins a fourth NUL,
/// and bit depth behind it is a closed set. Those are the checks text cannot
/// pass; the pixel-array offset must additionally clear both headers.
///
/// Two tighter rules were tried first, in round 1 of #379, and both refuse real
/// bitmaps — which is the failure this table exists to prevent, so neither is
/// used:
///
///   * `bfReserved1/2` at offsets 6..10 are specified as zero, but a bitmap
///     converted from a CUR or ICO carries the cursor hot-spot coordinates
///     there.
///   * a closed set of DIB sizes `{12, 16, 40, 52, 56, 64, 108, 124}` admits
///     five of the OS/2 2.x BITMAPCOREHEADER2 sizes, which are legally anything
///     in `16..=64`, and refuses the other 44.
///
/// Only 3 real BMPs exist on the build machine, all BITMAPINFOHEADER with zero
/// reserved words, so unlike the GIF sweep this is reasoned from the format
/// definitions rather than measured against a corpus — but the mechanism is the
/// one that demonstrably broke GIF, and a synthetic hot-spot / OS/2 bitmap does
/// sniff `txt-prose` under the old rule. Pinned by
/// `real_bmp_shapes_the_closed_set_refused`.
///
/// `bfSize` (offsets 2..6) is deliberately NOT compared against the file
/// length, which is what #379 proposed. Two reasons, both structural: this
/// function classifies from the `read_prefix(path, gzip, 8192)` buffer and has
/// no file length to compare against, and for a gzipped member the on-disk
/// length is the *compressed* length, so the comparison would be wrong exactly
/// where it was applied.
fn bmp_file_header(prefix: &[u8]) -> bool {
    if prefix.len() < 18 {
        return false;
    }
    let pixel_offset = u32::from_le_bytes([prefix[10], prefix[11], prefix[12], prefix[13]]);
    let dib_header_size = u32::from_le_bytes([prefix[14], prefix[15], prefix[16], prefix[17]]);
    if !(12..=124).contains(&dib_header_size) || pixel_offset < 14 + dib_header_size {
        return false;
    }
    // Colour planes then bit depth. BITMAPCOREHEADER declares u16 width and
    // height, every later header i32, which moves the pair from 22 to 26.
    let planes_at = if dib_header_size == 12 { 22 } else { 26 };
    let Some(f) = prefix.get(planes_at..planes_at + 4) else {
        return false;
    };
    u16::from_le_bytes([f[0], f[1]]) == 1
        && matches!(
            u16::from_le_bytes([f[2], f[3]]),
            // 0 is BI_JPEG / BI_PNG, where the DIB carries an embedded image.
            0 | 1 | 2 | 4 | 8 | 16 | 24 | 32
        )
}

/// Adobe Photoshop: `8BPS` is followed by a big-endian version, 1 for PSD and
/// 2 for PSB. Nothing else is defined, so a text file whose first word is
/// `8BPS` fails here on its fifth byte.
fn psd_version(prefix: &[u8]) -> bool {
    prefix.len() >= 6 && prefix[4] == 0 && matches!(prefix[5], 1 | 2)
}

/// RIFF container: `RIFF`, a little-endian chunk size, then a four-character
/// FORM type naming what the container actually holds. Requiring a known FORM
/// is what separates a WAV from a sentence that opens with the word "RIFF".
///
/// `ACON` is the animated-cursor FORM. It is listed because `ANI ` — which was
/// here on its own — is the file EXTENSION, not the FORM type, and no encoder
/// writes it: swept over every RIFF file on the build machine (195 files;
/// FORM types `WAVE` 158, `WEBP` 25, `ACON` 12), the closed set without `ACON`
/// refused all 12 real `.ani` files. Same defect shape as #379 one row up, so
/// it is corrected here rather than left for the closed set to be widened a
/// third time.
fn riff_form(prefix: &[u8]) -> bool {
    prefix.len() >= 12
        && matches!(
            &prefix[8..12],
            b"WAVE" | b"AVI " | b"WEBP" | b"RMID" | b"ACON" | b"CDDA" | b"PAL " | b"RDIB"
        )
}

/// Ogg page header: `OggS` then the stream structure version, which has been
/// 0 for the life of the format (RFC 3533 §6.1).
fn ogg_page(prefix: &[u8]) -> bool {
    prefix.len() >= 5 && prefix[4] == 0
}

/// FLAC stream: `fLaC` then a METADATA_BLOCK_HEADER whose block type must be
/// STREAMINFO (0) for the first block; the top bit is the last-block flag.
fn flac_metadata_block(prefix: &[u8]) -> bool {
    prefix.len() >= 5 && prefix[4] & 0x7f == 0
}

/// Autodesk FBX, binary flavour: the header is the 18 letters `Kaydara FBX
/// Binary`, two spaces, a NUL, then `0x1A 0x00` — 23 bytes before the uint32
/// version field. The three unprintable bytes are the entire discriminator;
/// the letters on their own are ordinary English, and they are *more* likely
/// to appear as prose inside this PR's own target corpus, a Unity/3D-asset
/// tree, than anywhere else. Measured through `sniff()`: a `.md` note opening
/// "Kaydara FBX Binary is the 20-byte magic that opens every binary FBX file
/// exported by Autodesk tools. " was `TxtProse` on `ca4d75a` and
/// `Binary`/`fbx` on this branch until this check existed, and `scan_file`
/// turns `Family::Binary` into "junk: binary content (fbx)" — never indexed.
fn fbx_header(prefix: &[u8]) -> bool {
    prefix.starts_with(b"Kaydara FBX Binary  \x00\x1a\x00")
}

/// ID3v2 tag header: `ID3`, a major version (2, 3 and 4 are the versions that
/// exist), a revision that is not the reserved 0xFF, a flags byte, and a
/// four-byte SYNCHSAFE size whose bytes each have the top bit clear.
///
/// Unqualified, this signature is three ASCII letters: a CSV whose first
/// column header is `ID3` classified `Csv` on `ca4d75a` and `Binary` on this
/// branch until the version byte was checked.
fn id3v2_header(prefix: &[u8]) -> bool {
    prefix.len() >= 10
        && matches!(prefix[3], 2..=4)
        && prefix[4] != 0xff
        && prefix[6..10].iter().all(|b| *b < 0x80)
}

/// PDF header: `%PDF-M.N` — a single-digit major version, `.`, a single-digit
/// minor version — immediately followed by an end-of-line marker, which the
/// spec requires right after the version (ISO 32000-1 §7.5.2, "the header
/// line shall be immediately followed by a comment... the header
/// itself... terminated by an end-of-line marker").
///
/// Unqualified, this signature is five ASCII characters including `%` and
/// `-`. Prose opening "%PDF- is the five byte header every PDF file begins
/// with. " sniffed `Family::Pdf` and was handed to the PDF extractor, which
/// cannot parse it (#403 — same class as #379/#380, filed separately: `%`
/// and `-` shrink the collision surface a lot, and the wrong answer is a
/// parse error rather than #379's silent junk reason). The qualifier is
/// exactly what makes it safe: a sentence has a space (or nothing) after
/// "1.7", never a CR/LF, and real generators always emit that break —
/// Adobe's own spec calls it out as required, not conventional.
fn pdf_header(prefix: &[u8]) -> bool {
    prefix.len() >= 9
        && prefix[5].is_ascii_digit()
        && prefix[6] == b'.'
        && prefix[7].is_ascii_digit()
        && matches!(prefix[8], b'\r' | b'\n')
}

/// Truevision TGA, which has no magic number at all — every byte of its
/// 18-byte header is data. Detection is therefore by CONSTRAINT: an image type
/// from the defined set, a pixel depth from the defined set, a colour-map
/// descriptor that must be all-zero when there is no colour map, and non-zero
/// dimensions.
///
/// The reason this is safe on text is byte 1 and byte 2: `color_map_type` is 0
/// or 1 and `image_type` is one of six values below 12, so both the second and
/// the third byte of the file have to be control characters. Prose, CSV, JSON
/// and source code fail on byte 1.
fn looks_like_tga_header(prefix: &[u8]) -> bool {
    if prefix.len() < 18 {
        return false;
    }
    let color_map_type = prefix[1];
    if color_map_type > 1 {
        return false;
    }
    // 1/2/3 uncompressed colour-mapped/true-colour/greyscale, 9/10/11 the
    // run-length encoded counterparts. Type 0 ("no image data") is excluded
    // deliberately: it carries no pixels, so nothing is lost by letting such a
    // file fall through to the text heuristics, and admitting it would make an
    // all-zero prefix a TGA.
    if !matches!(prefix[2], 1 | 2 | 3 | 9 | 10 | 11) {
        return false;
    }
    if !matches!(prefix[16], 8 | 15 | 16 | 24 | 32) {
        return false;
    }
    if color_map_type == 0 && prefix[3..8].iter().any(|b| *b != 0) {
        return false;
    }
    let width = u16::from_le_bytes([prefix[12], prefix[13]]);
    let height = u16::from_le_bytes([prefix[14], prefix[15]]);
    width > 0 && height > 0
}

/// POSIX/GNU tar: the `ustar` magic sits at offset 257 of the first 512-byte
/// header block. Five printable letters are not evidence on their own (the
/// `MAGIC_TABLE` invariant), so the header's own checksum has to agree: bytes
/// 148..156 hold, in octal, the sum of all 512 header bytes with that field
/// read as spaces. Text that happens to say `ustar` at byte 257 does not also
/// carry a correct checksum of itself 109 bytes earlier.
fn looks_like_tar_header(prefix: &[u8]) -> bool {
    let Some(header) = prefix.get(..512) else {
        return false;
    };
    if &header[257..262] != b"ustar" {
        return false;
    }
    let stored = header[148..156]
        .iter()
        .skip_while(|b| **b == b' ')
        .take_while(|b| (b'0'..=b'7').contains(*b))
        .fold(0u64, |acc, b| acc * 8 + u64::from(*b - b'0'));
    let computed: u64 = header
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                u64::from(b' ')
            } else {
                u64::from(*b)
            }
        })
        .sum();
    stored == computed
}

/// Name a zip container by its members: `"docx"`, `"pptx"`, `"xlsx"` or
/// `"epub"` (extracted), another document format autoindex has no extractor for
/// (`"xlsb"`, `"odt"`, …), or `"zip"` for anything else.
///
/// Office Open XML, OpenDocument and EPUB are all zips, so the `PK` magic alone
/// cannot tell a spreadsheet from a Takeout download — and calling a workbook
/// an "unextracted zip archive" tells its owner to unzip it, which yields a
/// folder of XML parts that is no more searchable than the file was. OOXML is
/// identified by its main part; OpenDocument and EPUB by the `mimetype` member
/// their container specs require, read through a bounded reader.
/// Route an OLE2 / Compound File Binary container by its top-level stream
/// names: [`Family::Xls`] for a `Workbook`/`Book` stream, [`Family::Doc`] for
/// a `WordDocument` stream, and `None` for anything else (an unrecognised OLE2
/// blob — PowerPoint, Visio, MSI, a 1C `.epf`, a crafted or truncated file).
///
/// `None` deliberately covers every failure: `cfb::CompoundFile::open` reports
/// a malformed, truncated or cyclic container as an `io::Err` rather than a
/// panic, and it reads only the header, FAT and directory (bounded by the file
/// size, since a declared sector past EOF fails the read), so this is safe on
/// hostile input and never has to open a stream to decide. The `.doc` ↔ `.xls`
/// precedence (Word before Excel) matches real files, which carry only one of
/// the two main streams.
fn ole2_family<F: Read + std::io::Seek>(f: F) -> Option<Family> {
    let comp = cfb::CompoundFile::open(f).ok()?;
    let mut xls = false;
    for entry in comp.read_root_storage() {
        if !entry.is_stream() {
            continue;
        }
        match entry.name() {
            "WordDocument" => return Some(Family::Doc),
            "Workbook" | "Book" => xls = true,
            _ => {}
        }
    }
    xls.then_some(Family::Xls)
}

fn zip_container_kind<R: Read + std::io::Seek>(z: &mut zip::ZipArchive<R>) -> &'static str {
    const PARTS: &[(&str, &str)] = &[
        ("word/document.xml", "docx"),
        ("xl/workbook.xml", "xlsx"),
        ("xl/workbook.bin", "xlsb"),
        ("ppt/presentation.xml", "pptx"),
    ];
    for (part, kind) in PARTS {
        if z.index_for_name(part).is_some() {
            return kind;
        }
    }
    // numpy.savez: a zip of `.npy` members.
    if !z.is_empty() && z.file_names().all(|n| n.is_ok_and(|n| n.ends_with(".npy"))) {
        return "npz";
    }
    let mut mime = Vec::with_capacity(64);
    if let Ok(e) = z.by_name("mimetype") {
        e.take(64).read_to_end(&mut mime).ok();
    }
    match mime.trim_ascii() {
        b"application/vnd.oasis.opendocument.text" => "odt",
        b"application/vnd.oasis.opendocument.spreadsheet" => "ods",
        b"application/vnd.oasis.opendocument.presentation" => "odp",
        b"application/epub+zip" => "epub",
        _ => "zip",
    }
}

/// What to tell the user about a document container autoindex recognizes but
/// cannot extract yet, or `None` for any other binary kind.
///
/// Like `archive_advice`, the reason names an action: the export that turns the
/// file into a format autoindex does index today.
pub fn unsupported_document_advice(binary_kind: &str) -> Option<String> {
    let (what, how) = match binary_kind {
        "xlsb" => ("Excel binary workbook", "save it as .xlsx"),
        "odt" => ("OpenDocument text", "export it as DOCX or PDF"),
        "ods" => ("OpenDocument spreadsheet", "save it as .xlsx"),
        "odp" => ("OpenDocument presentation", "save it as .pptx"),
        _ => return None,
    };
    Some(format!(
        "unsupported document format ({what}): autoindex has no extractor for it yet — \
         {how} to index it now"
    ))
}

/// What to tell the user about a data-science container autoindex recognizes
/// but does not read, or `None` for any other binary kind.
///
/// Reading Parquet, Arrow or HDF5 would add a large format library for files
/// whose owners can export them in one line, so the reason names the export.
/// A pickle is never loaded at all: unpickling runs code chosen by whoever
/// wrote the file.
pub fn unsupported_data_advice(binary_kind: &str) -> Option<String> {
    let (what, how) = match binary_kind {
        "parquet" => ("Parquet", "export it to CSV or JSON Lines"),
        "arrow" => ("Arrow IPC / Feather", "export it to CSV or JSON Lines"),
        "npy" | "npz" => ("NumPy array", "save the arrays you need as CSV"),
        "hdf5" => ("HDF5", "export the datasets you need to CSV"),
        "pickle" => {
            return Some(
                "Python pickle: autoindex never loads pickles (loading one runs code \
                 chosen by whoever wrote the file) — export the object to CSV or JSON \
                 from code you trust to index it"
                    .into(),
            )
        }
        _ => return None,
    };
    Some(format!(
        "unsupported data format ({what}): autoindex has no reader for it — \
         {how} to index it now"
    ))
}

/// What to tell the user about a file that is an ARCHIVE, or `None` for any
/// other binary kind.
///
/// autoindex never opens archives: unpacking is unbounded work on untrusted
/// input (zip bombs, path traversal, a 50 GB Takeout part inflating into the
/// state directory), and the honest alternative to doing that badly is saying
/// so. "binary content (zip)" is true and useless to someone whose entire
/// Google Takeout download is that one file — so the reason names the action.
pub fn archive_advice(binary_kind: &str, gzip: bool) -> Option<String> {
    // zip / tar / tar.gz open on their own (`xerj autoindex <file>`, see
    // `crate::archive`); a folder run still does not unpack archives it finds
    // inside the folder, because that would mirror every nested archive.
    let (what, how, opens) = match (binary_kind, gzip) {
        ("zip", _) => ("zip archive", "unzip <file>", true),
        ("tar", true) => ("gzip-compressed tar archive", "tar -xzf <file>", true),
        ("tar", false) => ("tar archive", "tar -xf <file>", true),
        ("7z", _) => ("7z archive", "7z x <file>", false),
        ("rar", _) => ("rar archive", "unrar x <file>", false),
        ("xz", _) => (
            "xz-compressed file",
            "xz -dk <file>, or tar -xJf <file> for a .tar.xz",
            false,
        ),
        _ => return None,
    };
    Some(if opens {
        format!(
            "unextracted {what}: a folder run does not open archives inside the folder — index it \
             on its own with `xerj autoindex <file>`, or extract it first ({how}) and run \
             autoindex on the extracted folder"
        )
    } else {
        format!(
            "unextracted {what}: autoindex does not open this archive format — extract it first \
             ({how}), then run autoindex on the extracted folder"
        )
    })
}

fn decode(bytes: &[u8]) -> (String, &'static str) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_string(), "utf-8"),
        Err(e) => {
            // Tolerate a multi-byte char cut at the prefix boundary.
            if e.valid_up_to() + 4 >= bytes.len() {
                (
                    String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned(),
                    "utf-8",
                )
            } else {
                let (s, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
                (s.into_owned(), WINDOWS_1252_LOSSY)
            }
        }
    }
}

/// Decode a whole byte buffer for extraction (same policy as sniffing).
pub fn decode_text(bytes: &[u8]) -> (String, &'static str) {
    decode(bytes)
}

/// Markdown extensions that conventionally carry a `---` frontmatter block.
/// Used to settle the one case the line-shape tier cannot: `- item` bullets and
/// `Key: value` prose are valid YAML too, so content alone cannot tell a short
/// markdown body from a YAML document (#2447). Extension is the same signal the
/// code branch above already trusts for "code vs prose is not reliably
/// content-sniffable".
fn is_markdown_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdx" | "mdown" | "mkd" | "mkdn" | "mdwn"
    )
}

fn classify_text(text: &str, nonblank: &[&str], md_named: bool) -> Family {
    // Email wins first: an RFC 5322 message opens with a header block whose lines
    // (`From:`/`Date:`/`Message-ID:`/…) would otherwise be misread as prose or a
    // key:value log. Gated on a STRONG header plus >=3 canonical headers so an
    // ordinary `key: value` config or YAML never trips it.
    // A mailbox is an email with a separator line in front of it, so it is
    // tested first: the separator is not a header, and without this branch the
    // `looks_like_email` gate below fails on line one and a multi-GB mailbox
    // falls through to prose — every message's headers indexed as body text and
    // the record cap cutting it off after the first few thousand sections.
    if looks_like_mbox(nonblank) {
        return Family::Mbox;
    }
    if looks_like_email(nonblank) {
        return Family::Eml;
    }

    // Structured families (JSON/HTML/XML/logs/SQL/CSV) win first, for the whole
    // file and — via the #551 frontmatter lookahead below — for a frontmatter
    // body too.
    if let Some(family) = classify_structured(text, nonblank) {
        return family;
    }

    // YAML — but a leading `---` is also the opening delimiter of markdown/prose
    // frontmatter (Jekyll, Hugo, Obsidian, Docusaurus, MkDocs, Astro, and Claude
    // Code skill files — including the two this repo ships). Without a lookahead
    // for the *closing* `---` and what follows it, every such file was handed to
    // the YAML extractor, which keeps the frontmatter mapping and the first
    // paragraph and discards the rest of the body (#551, silent data loss). If
    // the file opens with `---`, has a matching closing `---`, and the body after
    // it is not itself YAML, classify by that body so the whole document is
    // indexed. A pure/multi-document YAML file keeps YAML: the content after its
    // `---` document marker is still YAML — judged on line shape first and, when
    // that is inconclusive, by whether the body actually parses as a YAML stream
    // (#587).
    let leads_with_marker = nonblank.first().map(|l| l.trim() == "---").unwrap_or(false);
    if leads_with_marker {
        if let Some(close_offset) = nonblank.iter().skip(1).position(|l| l.trim() == "---") {
            let body = &nonblank[close_offset + 2..];
            // #587 item 3: this guard used to demand `body.len() >= 2`, so a
            // frontmatter file with a single non-blank body line still went to
            // the YAML extractor, which keeps the frontmatter mapping and drops
            // that line. One line is enough to judge on its shape.
            if !body.is_empty() {
                let body_text = body.join("\n");
                // #2447: a markdown *name* settles the question the line tier
                // cannot. `- item` bullets and `Key: value` prose are valid YAML
                // too, so a short markdown body under frontmatter failed
                // `yaml_like_count(body) * 2 < body.len()` and skipped the parse
                // tier entirely — falling through to `leads_with_marker` below,
                // which sent the whole file to the YAML extractor and dropped the
                // body. Measured on six realistic short-post shapes (bullet list,
                // link list, `Note:`/`Warning:` prose, heading + list, one-line
                // body, plain paragraph), four classified `Yaml`; the frontmatter
                // that every Jekyll/Hugo/Docusaurus/MkDocs/Astro page carries was
                // enough to make a docs corpus unsearchable. A `.md`/`.mdx` file
                // that opens with `---` has frontmatter there, not a YAML document
                // separator, so its body decides. `classify_structured` still runs
                // first, so a frontmatter-over-CSV/JSON body keeps its structured
                // family (#587 item 1).
                let body_decides = md_named || yaml_like_count(body) * 2 < body.len();
                if body_decides {
                    // #587 item 1: classify the body by its real structured family
                    // (JSON/CSV/HTML/logs/SQL), not prose-only, so a
                    // frontmatter-over-CSV/JSON body matches its frontmatter-less
                    // twin. `classify_structured` never re-enters this
                    // YAML/frontmatter branch, so a recursive frontmatter parse
                    // cannot occur. It runs before the parse tier below because
                    // JSON *is* valid YAML — measured over 36,936 real
                    // frontmatter-shaped files, putting the parse first pulled 341
                    // JSON bodies and one XML body back into `Yaml` and undid #587
                    // item 1 for them.
                    if let Some(family) = classify_structured(&body_text, body) {
                        return family;
                    }
                    // #587 item 2: the line-shape test above is not enough on its
                    // own — a genuine multi-document YAML stream whose later
                    // document is dominated by block scalars, comments and
                    // continuation lines fails it and was re-classified as prose,
                    // losing its per-document key structure. Parse the body: a real
                    // stream parses, a markdown body does not
                    // (`parses_as_yaml_stream`).
                    if md_named || !parses_as_yaml_stream(&body_text) {
                        return txt_kind(body);
                    }
                    // else: a real YAML stream — fall through to `Family::Yaml`.
                }
            }
        }
    }
    // #1142: `yaml_line_ratio` counts `Label:` prose headers and `- ` bullets
    // as YAML evidence, so "labeled prose" — a short `id:`/`title:` header
    // followed by `Statement:`/`Guidance:` paragraphs, the shape of every
    // NIST/OSCAL control file — scores ~0.7, went to the YAML extractor, and
    // was junk-filed (measured: 400 of 722 files in one corpus silently never
    // indexed). The discriminator the frontmatter branch already uses applies
    // here too: labeled prose does not parse as a YAML stream, a real
    // key:value mapping does. The parse only runs for files the line tier
    // already judged YAML-majority, and on the sniff prefix.
    if leads_with_marker || (yaml_line_ratio(nonblank) >= 0.6 && parses_as_yaml_stream(text)) {
        return Family::Yaml;
    }

    txt_kind(nonblank)
}

/// Header name of an RFC 5322 header line (`From`, `Content-Type`, `X-Mailer`),
/// or `None` if the line is not `Name: …` with an RFC 822 field name.
fn header_name(line: &str) -> Option<&str> {
    let colon = line.find(':')?;
    let name = &line[..colon];
    if name.is_empty()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || !name.as_bytes()[0].is_ascii_alphabetic()
    {
        return None;
    }
    Some(name)
}

/// Does this text open like an mbox mailbox? The first line must be a real
/// separator (`From <sender> <asctime date>` — `extract::mbox::is_from_line`,
/// the same predicate the splitter cuts on, so the two can never disagree about
/// what a mailbox is) AND what follows it must pass the email gate. Detected by
/// content, never by the `.mbox` extension: Thunderbird folders have no
/// extension at all, Apple Mail's file is literally named `mbox`, and a
/// `notes.mbox` that is not a mailbox must not be split as one.
fn looks_like_mbox(nonblank: &[&str]) -> bool {
    match nonblank.split_first() {
        Some((first, rest)) => {
            // A UTF-8 BOM in front of the first separator is still a mailbox;
            // the splitter drops the same three bytes at offset 0.
            let first = first.strip_prefix('\u{feff}').unwrap_or(first);
            crate::extract::mbox::is_from_line(first.as_bytes()) && looks_like_email(rest)
        }
        None => false,
    }
}

/// Does this text open like an email? Requires the first line to be a header, a
/// STRONG header (`From`/`Date`/`Message-ID`/`Received`/…) somewhere in the
/// opening block, and at least three canonical email headers total — enough to
/// separate a real message from a `key: value` config that merely uses colons.
fn looks_like_email(nonblank: &[&str]) -> bool {
    const STRONG: &[&str] = &[
        "from",
        "date",
        "message-id",
        "received",
        "return-path",
        "delivered-to",
        "dkim-signature",
    ];
    const KNOWN: &[&str] = &[
        "from",
        "to",
        "cc",
        "bcc",
        "subject",
        "date",
        "message-id",
        "received",
        "return-path",
        "reply-to",
        "in-reply-to",
        "references",
        "mime-version",
        "content-type",
        "content-transfer-encoding",
        "content-disposition",
        "delivered-to",
        "dkim-signature",
        "sender",
        "list-id",
        "authentication-results",
        "x-mailer",
    ];
    if !nonblank
        .first()
        .map(|l| header_name(l).is_some())
        .unwrap_or(false)
    {
        return false;
    }
    let mut strong = false;
    let mut known = 0usize;
    for line in nonblank.iter().take(50) {
        // Folded continuation lines (leading whitespace) are part of the header
        // block; the first line that is neither a header nor a fold is the body.
        let is_fold = line.starts_with(' ') || line.starts_with('\t');
        match header_name(line) {
            Some(name) => {
                let n = name.to_ascii_lowercase();
                if KNOWN.contains(&n.as_str()) {
                    known += 1;
                }
                if STRONG.contains(&n.as_str()) {
                    strong = true;
                }
            }
            None if is_fold => {}
            None => break,
        }
    }
    strong && known >= 3
}

/// The structured-family branches of [`classify_text`] — JSON/JSONL, HTML/XML,
/// logs, SQL dump, CSV — returning the first family that matches, or `None` to
/// continue to the YAML/prose fallbacks.
///
/// Extracted (#587) so the #551 frontmatter lookahead can classify its body by
/// the *same* structured rules rather than prose-only: before this, a
/// frontmatter-over-CSV/JSON file was classified `TxtProse` while its
/// frontmatter-less twin was `Csv`/`Json`. It intentionally does **not** look
/// at YAML or the `---` frontmatter marker, so running it over a body cannot
/// recurse back into the frontmatter lookahead.
fn classify_structured(text: &str, nonblank: &[&str]) -> Option<Family> {
    let trimmed = text.trim_start();
    // A lone `[section]` opening line that does not parse as JSON is a
    // TOML/INI table header (`[package]` in Cargo.toml, `[Unit]` in a
    // systemd unit), not a JSON array. Without this guard every such file
    // fell into the JSON branch below (any '['-opener passes
    // `looks_like_json_start`), reached the JSON extractor, and was junked
    // — which, for Cargo.toml, also silently disabled the cratecite
    // detector on every real repository (its crate table only holds
    // indexed files). Live-verified 2026-07-30: three Cargo.tomls junked
    // as "json candidate family" before this guard, indexed after.
    let ini_table_header = nonblank.first().is_some_and(|l| {
        let t = l.trim();
        t.starts_with('[')
            && t.ends_with(']')
            && serde_json::from_str::<serde_json::Value>(t).is_err()
    });
    // JSON / JSONL
    if !ini_table_header && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
        if nonblank.len() >= 2 {
            let parse_ok = nonblank
                .iter()
                .filter(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
                .count();
            if parse_ok * 10 >= nonblank.len() * 9 {
                return Some(Family::Jsonl);
            }
        } else if nonblank.len() == 1
            && serde_json::from_str::<serde_json::Value>(nonblank[0]).is_ok()
        {
            // single complete JSON line — treat as JSON value file
            return Some(Family::Json);
        }
        // Pretty-printed or multi-line JSON value.
        if looks_like_json_start(trimmed) {
            return Some(Family::Json);
        }
    }

    // HTML / XML — declaration within the first 256 bytes.
    let head_lc: String = text.chars().take(256).collect::<String>().to_lowercase();
    if head_lc.contains("<!doctype html") || head_lc.contains("<html") {
        return Some(Family::Html);
    }
    let xml_decl = head_lc.contains("<?xml");
    if xml_decl || (trimmed.starts_with('<') && text.contains("</")) {
        // xhtml disguised as xml?
        let lc: String = text.to_lowercase();
        if lc.contains("<html") || lc.contains("<body") {
            return Some(Family::Html);
        }
        // #1142: markdown that merely OPENS with an HTML fragment — a Hugo
        // `<!--- … --->` front-matter comment, an `<a name="…"></a>` anchor, a
        // floated `<div>` — took the XML branch here, and the XML extractor
        // junk-filed the not-well-formed document (whole chapters and every
        // `*-spans.md` convention page of one corpus). A whole-file markdown
        // signature outranks the leading `<`; only declared-`<?xml` documents
        // are exempt, so XML with embedded markdown CDATA keeps its family.
        if !xml_decl && markdown_signature(nonblank) {
            return None;
        }
        return Some(Family::Xml);
    }

    // Log lines
    if nonblank.len() >= 3 {
        let hits = nonblank
            .iter()
            .filter(|l| crate::extract::logs::probe_line(l))
            .count();
        if hits * 10 >= nonblank.len() * 6 {
            return Some(Family::Logs);
        }
    }

    // SQL dump (#1984, #2337). A dump carries top-level row data:
    // `INSERT INTO … VALUES (` or Postgres `COPY … FROM stdin`. Matches
    // inside comments, quotes, or dollar-quoted routine bodies do not
    // count — a migration that mentions INSERT, or a function whose body
    // inserts a row, is source. The dump extractor emits nothing for DDL,
    // so treating that file as a dump junked it ("no records extracted").
    // DDL alone returns None. A `.sql` name is then promoted to code in
    // `sniff_bytes`; the CSV probe below does not read a trailing `;` as
    // a delimiter. Row data that starts past the sniff prefix is caught
    // in `sniff_with_name`.
    if sql_dump_has_rows(text.as_bytes()) {
        return Some(Family::SqlDump);
    }
    if schema_ddl_in_head(text) {
        return None;
    }

    // CSV — dialect probe happens in caller; here just a cheap plausibility test.
    if nonblank.len() >= 2 && sniff_csv_dialect(nonblank).is_some() {
        return Some(Family::Csv);
    }

    None
}

/// `CREATE TABLE` inside the first 4 KiB, plus a statement terminator.
/// The same window the old dump rule used. Row data is decided separately.
fn schema_ddl_in_head(text: &str) -> bool {
    let head: String = text
        .chars()
        .take(4096)
        .collect::<String>()
        .to_ascii_uppercase();
    head.contains("CREATE TABLE") && text.contains(';')
}

/// Decoded prefix: schema DDL and no row statement yet. The file may still
/// hold `INSERT`/`COPY` past the 8 KiB sniff window.
fn prefix_is_schema_ddl(prefix: &[u8]) -> bool {
    let (text, _) = decode(prefix);
    schema_ddl_in_head(&text) && !sql_dump_has_rows(text.as_bytes())
}

fn file_contains_sql_row_data(path: &Path, gzip: bool) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    if gzip {
        scan_sql_row_data(flate2::read::MultiGzDecoder::new(file))
    } else {
        scan_sql_row_data(file)
    }
}

fn scan_sql_row_data(mut reader: impl Read) -> bool {
    let mut probe = SqlRowProbe::default();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return probe.finish(),
            Ok(n) => {
                if probe.push(&buf[..n]) {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
}

pub(crate) fn sql_dump_has_rows(bytes: &[u8]) -> bool {
    let mut probe = SqlRowProbe::default();
    probe.push(bytes) || probe.finish()
}

/// One step of [`SqlLex::feed`]. `n` visible code bytes were written to the
/// caller buffer. `end_stmt` is a `;` outside strings, comments, dollar
/// quotes, and parentheses.
pub(crate) struct SqlLexStep {
    pub n: u8,
    pub end_stmt: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SqlMode {
    Code,
    LineComment,
    Block,
    SQuote,
    SQuoteEsc,
    SQuoteEnd,
    DQuote,
    DQuoteEsc,
    DQuoteEnd,
    Tick,
    TickEsc,
    TickEnd,
    DollarOpen,
    Dollar,
}

/// Hides comments, quotes, and dollar-quoted bodies from the row-data probe,
/// and tells a statement scanner where a top-level statement ends.
///
/// The probe used to match `INSERT INTO … VALUES (` anywhere in the bytes.
/// A comment (`-- backfill: INSERT INTO t VALUES (1);`) or a PL/pgSQL body
/// (`AS $$ … INSERT INTO audit VALUES (1); … $$`) then classified a schema
/// file as a dump. The dump extractor emits no rows for that file, and
/// `scan_file` junked it (#2337).
pub(crate) struct SqlLex {
    mode: SqlMode,
    /// MySQL identifier quotes. Off for the row probe: a Markdown fence is
    /// also backticks, and hiding them would miss `INSERT` inside a README
    /// code block (#360). The statement scanner keeps them on.
    mask_ticks: bool,
    /// `-` or `/` in code, waiting for the second byte of `--` or `/*`.
    hold: Option<u8>,
    block_star: bool,
    dollar_tag: Vec<u8>,
    dollar_closer: Vec<u8>,
    dollar_at: usize,
    paren: i32,
}

impl Default for SqlLex {
    fn default() -> Self {
        Self {
            mode: SqlMode::Code,
            mask_ticks: true,
            hold: None,
            block_star: false,
            dollar_tag: Vec::new(),
            dollar_closer: Vec::new(),
            dollar_at: 0,
            paren: 0,
        }
    }
}

impl SqlLex {
    pub(crate) fn feed(&mut self, b: u8, out: &mut [u8; 2]) -> SqlLexStep {
        let mut n = 0usize;
        let mut end_stmt = false;
        // A held byte or an aborted `$` / quote is replayed by looping, not
        // by recursion. Four steps covers hold-replay plus one abort.
        for _ in 0..4 {
            match self.mode {
                SqlMode::LineComment => {
                    if b == b'\n' {
                        self.mode = SqlMode::Code;
                    }
                    break;
                }
                SqlMode::Block => {
                    if self.block_star {
                        self.block_star = false;
                        if b == b'/' {
                            self.mode = SqlMode::Code;
                        } else if b == b'*' {
                            self.block_star = true;
                        }
                    } else if b == b'*' {
                        self.block_star = true;
                    }
                    break;
                }
                SqlMode::SQuoteEsc | SqlMode::DQuoteEsc | SqlMode::TickEsc => {
                    self.mode = match self.mode {
                        SqlMode::SQuoteEsc => SqlMode::SQuote,
                        SqlMode::DQuoteEsc => SqlMode::DQuote,
                        _ => SqlMode::Tick,
                    };
                    break;
                }
                SqlMode::SQuote | SqlMode::DQuote | SqlMode::Tick => {
                    let (q, esc, end) = match self.mode {
                        SqlMode::DQuote => (b'"', SqlMode::DQuoteEsc, SqlMode::DQuoteEnd),
                        SqlMode::Tick => (b'`', SqlMode::TickEsc, SqlMode::TickEnd),
                        _ => (b'\'', SqlMode::SQuoteEsc, SqlMode::SQuoteEnd),
                    };
                    if b == b'\\' {
                        self.mode = esc;
                    } else if b == q {
                        self.mode = end;
                    }
                    break;
                }
                SqlMode::SQuoteEnd | SqlMode::DQuoteEnd | SqlMode::TickEnd => {
                    let (q, inside) = match self.mode {
                        SqlMode::DQuoteEnd => (b'"', SqlMode::DQuote),
                        SqlMode::TickEnd => (b'`', SqlMode::Tick),
                        _ => (b'\'', SqlMode::SQuote),
                    };
                    if b == q {
                        self.mode = inside;
                        break;
                    }
                    self.mode = SqlMode::Code;
                    continue;
                }
                SqlMode::Dollar => {
                    if self.dollar_at < self.dollar_closer.len()
                        && b == self.dollar_closer[self.dollar_at]
                    {
                        self.dollar_at += 1;
                        if self.dollar_at == self.dollar_closer.len() {
                            self.mode = SqlMode::Code;
                            self.dollar_at = 0;
                        }
                    } else if !self.dollar_closer.is_empty() && b == self.dollar_closer[0] {
                        self.dollar_at = 1;
                    } else {
                        self.dollar_at = 0;
                    }
                    break;
                }
                SqlMode::DollarOpen => {
                    if self.dollar_tag.is_empty() && b == b'$' {
                        self.dollar_closer = b"$$".to_vec();
                        self.dollar_at = 0;
                        self.mode = SqlMode::Dollar;
                        break;
                    }
                    if (self.dollar_tag.is_empty() && (b.is_ascii_alphabetic() || b == b'_'))
                        || (!self.dollar_tag.is_empty()
                            && self.dollar_tag.len() < 128
                            && (b.is_ascii_alphanumeric() || b == b'_'))
                    {
                        self.dollar_tag.push(b);
                        break;
                    }
                    if b == b'$' && !self.dollar_tag.is_empty() {
                        let mut closer = Vec::with_capacity(self.dollar_tag.len() + 2);
                        closer.push(b'$');
                        closer.append(&mut self.dollar_tag);
                        closer.push(b'$');
                        self.dollar_closer = closer;
                        self.dollar_at = 0;
                        self.mode = SqlMode::Dollar;
                        break;
                    }
                    // `$1` and other non-quotes. The `$` and the tag are not
                    // keywords; the current byte is real code.
                    self.dollar_tag.clear();
                    self.mode = SqlMode::Code;
                    continue;
                }
                SqlMode::Code => {
                    if let Some(h) = self.hold.take() {
                        if h == b'-' && b == b'-' {
                            self.mode = SqlMode::LineComment;
                            break;
                        }
                        if h == b'/' && b == b'*' {
                            self.mode = SqlMode::Block;
                            self.block_star = false;
                            break;
                        }
                        self.emit_visible(h, out, &mut n, &mut end_stmt);
                        continue;
                    }
                    if b == b'-' || b == b'/' {
                        self.hold = Some(b);
                        break;
                    }
                    if b == b'\'' {
                        self.mode = SqlMode::SQuote;
                        break;
                    }
                    if b == b'"' {
                        self.mode = SqlMode::DQuote;
                        break;
                    }
                    if b == b'`' && self.mask_ticks {
                        self.mode = SqlMode::Tick;
                        break;
                    }
                    if b == b'$' {
                        self.dollar_tag.clear();
                        self.mode = SqlMode::DollarOpen;
                        break;
                    }
                    self.emit_visible(b, out, &mut n, &mut end_stmt);
                    break;
                }
            }
        }
        SqlLexStep {
            n: n as u8,
            end_stmt,
        }
    }

    /// A `-` or `/` held at EOF is code, not the start of a comment.
    pub(crate) fn flush_hold(&mut self) -> Option<u8> {
        if self.mode == SqlMode::Code {
            self.hold.take()
        } else {
            self.hold = None;
            None
        }
    }

    fn emit_visible(&mut self, b: u8, out: &mut [u8; 2], n: &mut usize, end_stmt: &mut bool) {
        if *n >= out.len() {
            return;
        }
        if b == b'(' {
            self.paren = self.paren.saturating_add(1);
        } else if b == b')' {
            self.paren = self.paren.saturating_sub(1);
        } else if b == b';' && self.paren == 0 {
            *end_stmt = true;
        }
        out[*n] = b;
        *n += 1;
    }
}

fn is_sql_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Streaming, ASCII-case-insensitive search for dump row data:
/// `INSERT [IGNORE] INTO … VALUES (` or `COPY … FROM stdin`.
///
/// The two halves of each pattern can be far apart (a wide column list,
/// or pg_dump's schema section), so a flag remembers the opener and the
/// window only has to hold one keyword.
struct SqlRowProbe {
    /// Recent uppercase bytes. Long enough for `INSERT IGNORE INTO`.
    win: Vec<u8>,
    trimmed: bool,
    seen_insert_into: bool,
    seen_copy: bool,
    /// Whitespace after a completed `VALUES`, waiting for `(`.
    values_ws: bool,
    /// Whitespace after a completed `FROM` (and a prior `COPY`), waiting
    /// for `STDIN`.
    from_ws: bool,
    /// How many leading bytes of `STDIN` are matched.
    stdin_at: u8,
    /// `STDIN` letters are complete; the next byte decides the boundary.
    stdin_done: bool,
    /// The next identifier is the first word of a statement. `INSERT` /
    /// `COPY` count only there: a routine body (`BEGIN INSERT … END`) is
    /// not a dump (#2337).
    at_stmt: bool,
    /// The current statement opened with `INSERT`.
    stmt_insert: bool,
    /// Comments, quotes, and dollar quotes are not row data (#2337).
    lex: SqlLex,
}

const SQL_ROW_WIN: usize = 96;

impl Default for SqlRowProbe {
    fn default() -> Self {
        Self {
            win: Vec::with_capacity(SQL_ROW_WIN),
            trimmed: false,
            seen_insert_into: false,
            seen_copy: false,
            values_ws: false,
            from_ws: false,
            stdin_at: 0,
            stdin_done: false,
            at_stmt: true,
            stmt_insert: false,
            // Backticks stay visible. ``` fences in a README are not MySQL
            // identifier quotes; masking them hides the INSERT the dump
            // sniff has to see (#360).
            lex: SqlLex {
                mask_ticks: false,
                ..SqlLex::default()
            },
        }
    }
}

impl SqlRowProbe {
    fn push(&mut self, chunk: &[u8]) -> bool {
        chunk.iter().any(|&b| self.feed(b))
    }

    /// EOF is a word boundary, so a statement that ends on `STDIN` still hits.
    fn finish(&mut self) -> bool {
        let flushed = self.lex.flush_hold().is_some_and(|b| self.push_byte(b));
        flushed || self.push_byte(b'\n')
    }

    fn feed(&mut self, b: u8) -> bool {
        let mut buf = [0u8; 2];
        let step = self.lex.feed(b, &mut buf);
        let hit = (0..step.n as usize).any(|i| self.push_byte(buf[i]));
        if step.end_stmt {
            self.at_stmt = true;
            self.stmt_insert = false;
            self.seen_copy = false;
            self.seen_insert_into = false;
            self.values_ws = false;
            self.from_ws = false;
            self.stdin_at = 0;
            self.stdin_done = false;
        }
        hit
    }

    fn push_byte(&mut self, b: u8) -> bool {
        let u = b.to_ascii_uppercase();
        let boundary = !is_sql_ident(u);

        if self.stdin_done {
            self.stdin_done = false;
            if boundary {
                return true;
            }
        }
        if self.values_ws {
            if u == b'(' {
                return true;
            }
            if !u.is_ascii_whitespace() {
                self.values_ws = false;
            }
        }
        if self.from_ws {
            if u == b'S' {
                self.from_ws = false;
                self.stdin_at = 1;
            } else if !u.is_ascii_whitespace() {
                self.from_ws = false;
            }
        } else if self.stdin_at > 0 {
            const STDIN: &[u8] = b"STDIN";
            if self.stdin_at < STDIN.len() as u8 && u == STDIN[self.stdin_at as usize] {
                self.stdin_at += 1;
                if self.stdin_at == STDIN.len() as u8 {
                    self.stdin_at = 0;
                    self.stdin_done = true;
                }
            } else {
                self.stdin_at = 0;
            }
        }

        if boundary && self.win.last().is_some_and(|c| is_sql_ident(*c)) {
            // The first word decides whether this statement can be row data.
            // `CREATE PROCEDURE … INSERT INTO t VALUES (1)` is still DDL.
            if self.at_stmt {
                self.at_stmt = false;
                self.stmt_insert = self.ends_with_word(b"INSERT");
                self.seen_copy = self.ends_with_word(b"COPY");
                self.seen_insert_into = false;
            }
            if self.seen_insert_into && self.ends_with_word(b"VALUES") {
                if u == b'(' {
                    return true;
                }
                if u.is_ascii_whitespace() {
                    self.values_ws = true;
                }
            }
            if self.seen_copy && self.ends_with_word(b"FROM") && u.is_ascii_whitespace() {
                self.from_ws = true;
            }
            if self.stmt_insert && self.ends_with_word(b"INTO") && self.win_is_insert_into() {
                self.seen_insert_into = true;
            }
        } else if self.at_stmt && boundary && !u.is_ascii_whitespace() {
            self.at_stmt = false;
            self.stmt_insert = false;
            self.seen_copy = false;
        }

        self.win.push(u);
        if self.win.len() > SQL_ROW_WIN {
            let extra = self.win.len() - SQL_ROW_WIN;
            self.win.drain(..extra);
            self.trimmed = true;
        }
        false
    }

    fn ends_with_word(&self, word: &[u8]) -> bool {
        if self.win.len() < word.len() || !self.win.ends_with(word) {
            return false;
        }
        let start = self.win.len() - word.len();
        if start == 0 {
            // A trimmed window hid the preceding byte, so a keyword sitting
            // on that edge is not evidence. The file start (never trimmed)
            // is a real boundary.
            return !self.trimmed;
        }
        !is_sql_ident(self.win[start - 1])
    }

    /// Window ends at the last letter of `INTO`. True for `INSERT INTO` and
    /// `INSERT IGNORE INTO`, whitespace only between the words.
    fn win_is_insert_into(&self) -> bool {
        let Some(into_at) = self.word_at_end(b"INTO") else {
            return false;
        };
        let after_prev = skip_ws_back(&self.win, into_at);
        if after_prev == into_at {
            return false;
        }
        if let Some(ign_at) = word_at_end(&self.win[..after_prev], b"IGNORE", self.trimmed) {
            let after_insert = skip_ws_back(&self.win, ign_at);
            if after_insert == ign_at {
                return false;
            }
            return word_at_end(&self.win[..after_insert], b"INSERT", self.trimmed).is_some();
        }
        word_at_end(&self.win[..after_prev], b"INSERT", self.trimmed).is_some()
    }

    fn word_at_end(&self, word: &[u8]) -> Option<usize> {
        word_at_end(&self.win, word, self.trimmed)
    }
}

fn word_at_end(win: &[u8], word: &[u8], trimmed: bool) -> Option<usize> {
    if win.len() < word.len() || !win.ends_with(word) {
        return None;
    }
    let start = win.len() - word.len();
    if start == 0 {
        if trimmed {
            return None;
        }
    } else if is_sql_ident(win[start - 1]) {
        return None;
    }
    Some(start)
}

fn skip_ws_back(win: &[u8], mut end: usize) -> usize {
    while end > 0 && win[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

fn looks_like_json_start(t: &str) -> bool {
    // Pretty-printed JSON, and a JSON value cut off by the 8 KiB sniff
    // prefix, parse as one value or fail because the input ran out. Either
    // one is JSON. A `{`/`[` opener that is prose fails with a syntax error
    // instead and must not take this family.
    //
    // The previous test ("the first ~200 chars contain `:`, `[` or `{`") was
    // true for every opener — the opener itself is one of those bytes — so a
    // README whose first line is a badge or link row
    // (`[![CI](badge.svg)](https://…/actions)`, `[Docs](https://x) | [Discord](https://y)`)
    // sniffed as JSON and the extractor junked it (#1983). `](` outside a
    // JSON string is a markdown link, including the link texts that happen
    // to be JSON values (`[true](https://…)`, `[1](https://…)`). Valid JSON
    // can contain that byte pair only inside a string.
    if first_line_has_markdown_link(t) {
        return false;
    }
    use serde::Deserialize as _;
    let mut de = serde_json::Deserializer::from_str(t);
    match serde_json::Value::deserialize(&mut de) {
        Ok(_) => true,
        Err(e) => e.is_eof(),
    }
}

/// `](` outside a JSON string on the first line: a markdown link or badge.
fn first_line_has_markdown_link(t: &str) -> bool {
    let line = t.lines().next().unwrap_or("").trim();
    if !line.starts_with('[') {
        return false;
    }
    let b = line.as_bytes();
    let mut in_string = false;
    let mut escape = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_string {
            if escape {
                escape = false;
            } else if c == b'\\' {
                escape = true;
            } else if c == b'"' {
                in_string = false;
            }
        } else if c == b'"' {
            in_string = true;
        } else if c == b']' && b.get(i + 1) == Some(&b'(') {
            return true;
        }
        i += 1;
    }
    false
}

fn yaml_line_ratio(nonblank: &[&str]) -> f64 {
    if nonblank.len() < 3 {
        return 0.0;
    }
    yaml_like_count(nonblank) as f64 / nonblank.len() as f64
}

/// Count of lines that read as YAML mapping/sequence entries. Shared by
/// `yaml_line_ratio` and the frontmatter lookahead (#551) so both apply the
/// identical definition of "YAML-like line" — unlike `yaml_line_ratio` this has
/// no `< 3` short-circuit, so a short frontmatter body is judged on its content.
fn yaml_like_count(lines: &[&str]) -> usize {
    let re = regex::Regex::new(r"^\s*(- )?[\w.@/-]+:(\s|$)").unwrap();
    lines
        .iter()
        .filter(|l| {
            let t = l.trim_start();
            // Markdown task-list items (`- [ ]` / `- [x]`) are NOT YAML
            // evidence: `- [ ] text` is invalid YAML (flow sequence followed
            // by a scalar), while checklists are everywhere in real notes.
            // Counting them here routed whole checklist files into the YAML
            // extractor, which can only junk-file them.
            let checkbox =
                t.starts_with("- [ ] ") || t.starts_with("- [x] ") || t.starts_with("- [X] ");
            re.is_match(l) || (t.starts_with("- ") && !checkbox)
        })
        .count()
}

/// #1142: does this text carry a whole-file markdown signature — at least one
/// ATX heading plus three further markdown marker lines (list items, table
/// rows, fences, links/images)? Used only to keep markdown that opens with an
/// HTML fragment out of the XML family, whose extractor junk-files
/// not-well-formed documents. Real XML/HTML documents carry no ATX headings,
/// so the pairing is one-sided on purpose. Measured on the corpus that exposed
/// the defect: `cover.md` 2 headings + 13 markers, `sec5_authenticators.md`
/// 77 markers, semconv `http-spans.md` 83 — all junked as XML before, all
/// text afterwards.
fn markdown_signature(nonblank: &[&str]) -> bool {
    let atx = |t: &str| {
        let hashes = t.chars().take_while(|c| *c == '#').count();
        (1..=6).contains(&hashes)
            && t[hashes..].starts_with(' ')
            && !t[hashes + 1..].trim().is_empty()
    };
    let mut has_heading = false;
    let mut markers = 0usize;
    for l in nonblank {
        let t = l.trim_start();
        if atx(t) {
            has_heading = true;
            continue;
        }
        let marker = t.starts_with("- ")
            || t.starts_with("* ")
            || t.starts_with("+ ")
            || t.starts_with('|')
            || t.starts_with("```")
            || t.contains("](");
        if marker {
            markers += 1;
        }
    }
    has_heading && markers >= 3
}

/// Does `text` parse as a YAML stream of structured documents — i.e. was the
/// `---` a *document separator* in a multi-document stream rather than the
/// closing fence of a markdown frontmatter block?
///
/// This is the second tier of the frontmatter lookahead's "is the body YAML?"
/// question (#587 item 2). The first tier is line shape — a body whose lines
/// are majority `key:` / `- item` is YAML, which is what real k8s/Ansible/
/// OpenAPI streams look like. That tier alone mis-fired on a genuine stream
/// whose later document is dominated by block scalars, comments and
/// continuation lines: none of those lines are `key:`-shaped, so the body read
/// as prose and the stream lost its per-document key structure. The
/// discriminator that separates the two precisely is that
/// markdown-with-frontmatter is *invalid* as a YAML stream — its body halts
/// `serde_yaml`'s iterator, the same property `yaml_x.rs:19-25` relies on —
/// while a real multi-document stream parses.
///
/// Every document must therefore parse (a scalar document, which is what a
/// markdown paragraph decodes to, and any parse error both disqualify) and at
/// least one must be a mapping or a sequence; an empty document is neutral.
/// Observed with serde_yaml 0.9: a markdown body yields `String` then `did not
/// find expected <document start>`; a markdown task list, table, fenced block
/// or `**bold**` opener errors on the first document; a CSV or numbered-list
/// body yields one `String`; a prose-heavy YAML document yields a `Mapping`.
///
/// The parse runs on at most the 8 KiB sniff prefix, only for a body the line
/// tier already judged non-YAML, and only *after* `classify_structured` has had
/// its say — JSON is valid YAML, so running it earlier would pull JSON bodies
/// back into `Yaml` and undo #587 item 1 (measured: 341 files).
///
/// The loop cannot spin: `serde_yaml`'s multi-document iterator does not
/// advance past a document that fails to parse, and this returns on the first
/// error rather than continuing.
///
/// Residual, stated rather than hidden: a frontmatter body that is *literally*
/// a YAML mapping written without `key:`-shaped lines (`Last updated: 2026-01-01`
/// — a key containing a space fails the line-shape regex) parses, so it is
/// called YAML. It has to parse cleanly end to end for that, which no markdown
/// containing a list, a table, a fenced block, an emphasis opener or two
/// consecutive paragraphs does.
fn parses_as_yaml_stream(text: &str) -> bool {
    use serde::Deserialize as _;
    // #3157: count expanded nodes first. `Value` materialises every alias
    // as a deep copy, so an alias bomb expands past any memory the process
    // has; the budget aborts the count long before that. An over-budget
    // stream is not YAML. An unparseable stream keeps the existing path
    // below, which returns false on the first error.
    if matches!(
        crate::yaml_budget::check_yaml_node_budget(
            text,
            crate::yaml_budget::yaml_node_budget(text)
        ),
        crate::yaml_budget::YamlBudgetOutcome::OverBudget
    ) {
        return false;
    }
    let mut structured = 0usize;
    for de in serde_yaml::Deserializer::from_str(text) {
        match serde_yaml::Value::deserialize(de) {
            Ok(serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)) => structured += 1,
            // `---` on its own, or a comment-only document: carries no
            // evidence either way.
            Ok(serde_yaml::Value::Null) => {}
            // A scalar document is what prose decodes to; an error means this
            // is not a YAML stream at all.
            Ok(_) | Err(_) => return false,
        }
    }
    structured > 0
}

fn txt_kind(nonblank: &[&str]) -> Family {
    if nonblank.is_empty() {
        return Family::TxtLines;
    }
    // NOTE — a whitespace-density guard ("text over 4 KiB with under 5%
    // whitespace is pixel soup, junk it") was proposed here to catch raw TGA
    // and `.bytes` payloads that decode into printable characters. It is not
    // present, deliberately, because low whitespace density does not mean
    // "not text":
    //
    //   * Chinese, Japanese, Korean, Thai, Lao, Khmer and Burmese prose is
    //     scriptio continua — `nonblank` comes from `text.lines()`, so the
    //     newlines are already stripped and only INTRA-LINE whitespace counts,
    //     which those scripts do not have. Every such document over ~4 KiB
    //     would be junked, in every corpus, worldwide.
    //   * base64 blobs, hex dumps, FASTA/genomic sequences, single-line
    //     minified payloads and long-token files are all legitimate text with
    //     near-zero whitespace.
    //   * `failure_resume_http_tests::legacy_key_collision_fails_before_
    //     visibility_with_scoped_guidance` builds a 65,537-byte fixture of one
    //     repeated ASCII letter. With the guard in place that file sniffs as
    //     binary and the run exits 3 instead of 0 — the false positive is
    //     reachable from this repo's own suite.
    //
    // A real TGA is caught by `looks_like_tga_header` in `sniff_bytes`, on the
    // structure of its 18-byte header. The byte-statistics version of that
    // check ("mostly non-ASCII under the windows-1252 fallback") was tried and
    // removed in the same breath as this one and for the same reason: it
    // junked Cyrillic, Greek, Hebrew, Arabic and mixed Japanese prose.
    // Bounding what a magic-less binary costs is the right fix for the concern
    // those guards existed for; silently deleting files that look unusual is
    // not. Tracked as #381, which measures the gap this NOTE leaves open: a
    // 4,194,495-byte printable NUL-free blob sniffs `txt-prose` and expands
    // into 2048 indexed records.
    let avg_len = nonblank.iter().map(|l| l.len()).sum::<usize>() as f64 / nonblank.len() as f64;
    if avg_len > 60.0 {
        return Family::TxtProse;
    }
    // A handful of short lines in a note-like file is still prose.
    if nonblank.len() <= 5 {
        return Family::TxtProse;
    }

    // Line LENGTH alone splits documents of the same kind.  A markdown
    // postmortem with `## Headings` averages ~50 chars over 7 lines and used
    // to land in TxtLines, while a 5-line runbook averaging 59 chars landed in
    // TxtProse — same content type, two different families, therefore two
    // different datasets with two different field names (`text` vs `body`).
    // Cross-index BM25 statistics are then incomparable and a caller has to
    // query both fields.
    //
    // Sentence density is the property that actually distinguishes a document
    // from a record stream: prose lines end in terminal punctuation, whereas
    // log lines, CSV rows and source code do not.  Measured on a mixed corpus:
    // markdown 0.43-0.57, nginx access logs 0.00, syslog 0.20, Rust/Python/JS
    // source 0.00-0.10.
    let sentences = nonblank
        .iter()
        .filter(|l| {
            let t = l.trim_end();
            t.ends_with('.') || t.ends_with('!') || t.ends_with('?')
        })
        .count();
    let sentence_ratio = sentences as f64 / nonblank.len() as f64;
    if sentence_ratio >= 0.40 {
        return Family::TxtProse;
    }

    // Hard-wrapped markdown rescue. Sentence density per LINE undercounts
    // prose whose author wraps at ~70-80 columns: sentences end mid-line, so
    // a five-paragraph note with a `# Title` scores ~0.30 and landed in
    // TxtLines — which silently cost it its title, its section anchors, and
    // (second brain) its wikilink detection. Content evidence, not the
    // extension: a file that OPENS with an ATX heading and shows either
    // markdown link syntax or some terminal punctuation is a markdown
    // document. The heading-opener requirement keeps shebang'd scripts
    // (`#!…`) and most code/config out; the second signal keeps out comment
    // banners over pure record streams.
    let md_link = nonblank
        .iter()
        .any(|l| l.contains("[[") || l.contains("]("));
    if md_heading(nonblank[0]) && (md_link || sentence_ratio >= 0.20) {
        return Family::TxtProse;
    }
    Family::TxtLines
}

/// `# Title` … `###### Title` — an ATX markdown heading (1-6 `#`, a space,
/// then text). `#!/bin/sh` and bare `#` fail the space-then-text rule.
fn md_heading(line: &str) -> bool {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && t.as_bytes().get(hashes) == Some(&b' ') && t.len() > hashes + 1
}

/// Quote-aware field split (supports " and ' quoting).
fn split_quoted(line: &str, delim: u8) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else if c as u32 == delim as u32 {
                    fields.push(std::mem::take(&mut cur));
                } else {
                    cur.push(c);
                }
            }
        }
    }
    fields.push(cur);
    fields
}

fn sniff_csv_dialect(nonblank: &[&str]) -> Option<CsvDialect> {
    if nonblank.len() < 2 {
        return None;
    }
    let sample: Vec<&str> = nonblank.iter().take(64).copied().collect();
    let mut best: Option<(u8, usize)> = None; // (delim, field count)
    for delim in *b",;\t|" {
        let counts: Vec<usize> = sample
            .iter()
            .map(|l| split_quoted(l, delim).len())
            .collect();
        let first = counts[0];
        if first < 2 {
            continue;
        }
        let consistent = counts.iter().filter(|&&c| c == first).count();
        // ≥90% of lines share the same field count
        if consistent * 10 >= counts.len() * 9 {
            match best {
                Some((_, bc)) if bc >= first => {}
                _ => best = Some((delim, first)),
            }
        }
    }
    let (delim, _) = best?;
    let head_fields = split_quoted(sample[0], delim);
    let numericish = |s: &str| {
        let t = s.trim();
        !t.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | '+'))
            && t.chars().any(|c| c.is_ascii_digit())
    };
    let has_header = {
        let mut distinct = std::collections::HashSet::new();
        let all_nonnum = head_fields.iter().all(|f| !numericish(f));
        let all_distinct = head_fields
            .iter()
            .all(|f| distinct.insert(f.trim().to_string()));
        let body_has_num = sample
            .iter()
            .skip(1)
            .any(|l| split_quoted(l, delim).iter().any(|f| numericish(f)));
        all_nonnum && all_distinct && body_has_num
    };
    // decimal comma: with ';' delimiter, a meaningful share of fields look like 12,3
    let decimal_comma = if delim == b';' {
        let re = regex::Regex::new(r"^-?\d{1,9},\d+$").unwrap();
        let (mut num, mut hits) = (0usize, 0usize);
        for l in sample.iter().skip(if has_header { 1 } else { 0 }) {
            for f in split_quoted(l, delim) {
                let t = f.trim().to_string();
                if numericish(&t) {
                    num += 1;
                    if re.is_match(&t) {
                        hits += 1;
                    }
                }
            }
        }
        num > 0 && hits * 10 >= num * 3
    } else {
        false
    };
    Some(CsvDialect {
        delim,
        has_header,
        decimal_comma,
    })
}

#[cfg(test)]
mod unity_sniff_tests {
    use super::*;
    use std::path::Path;

    fn sniff_str(s: &str, name: &str) -> Family {
        sniff_bytes(s.as_bytes(), Path::new(name), Path::new(name), false)
            .unwrap()
            .family
    }

    /// A real RFC 5322 message classifies as `Eml`; a `key: value` config or a
    /// YAML file that merely uses colons must NOT (the detector is gated on a
    /// strong header plus >=3 canonical email headers).
    #[test]
    fn email_is_detected_but_config_is_not() {
        let email = "From: Dana Klein <dklein@amazon.com>\n\
                     To: Alex Rivard <alex@xerj.org>\n\
                     Subject: Acquisition next steps\n\
                     Date: Tue, 15 Jul 2026 09:12:00 -0700\n\
                     Message-ID: <deal-1@amazon.com>\n\
                     MIME-Version: 1.0\n\n\
                     Alex, let's move to a term sheet.\n";
        assert_eq!(sniff_str(email, "m.eml"), Family::Eml);

        // A config with colons — one weak match ("subject"? no), no strong header.
        let config = "name: myapp\nversion: 1.2.3\nport: 8080\ndebug: true\n";
        assert_ne!(sniff_str(config, "app.yml"), Family::Eml);

        // Even a file that happens to have `to:`/`from:` keys but no strong
        // header and <3 canonical headers stays out.
        let sneaky = "to: the moon\nsubject: rockets\ncargo: fuel\n";
        assert_ne!(sniff_str(sneaky, "notes.txt"), Family::Eml);
    }

    #[test]
    fn unity_tagged_yaml_is_detected_by_header_not_extension() {
        let scene =
            "%YAML 1.1\n%TAG !u! tag:unity3d.com,2011:\n--- !u!1 &123\nGameObject:\n  m_Name: X\n";
        assert_eq!(sniff_str(scene, "Main.unity"), Family::UnityYaml);
        assert_eq!(
            sniff_str(scene, "renamed.txt"),
            Family::UnityYaml,
            "content decides, never the extension"
        );
    }

    #[test]
    fn a_bom_before_the_yaml_directive_is_tolerated() {
        let scene =
            "\u{feff}%YAML 1.1\n%TAG !u! tag:unity3d.com,2011:\n--- !u!1 &1\nGameObject:\n  m_Name: X\n";
        assert_eq!(sniff_str(scene, "Main.unity"), Family::UnityYaml);
    }

    #[test]
    fn meta_needs_the_first_line_rule_and_a_guid() {
        let meta =
            "fileFormatVersion: 2\nguid: 9f1c4d0ab2e34f6\nMonoImporter:\n  serializedVersion: 2\n";
        assert_eq!(sniff_str(meta, "Player.cs.meta"), Family::UnityMeta);
        let stray = "config: true\nfileFormatVersion: 2\nguid: abc\n";
        assert_ne!(
            sniff_str(stray, "some.yaml"),
            Family::UnityMeta,
            "guid keys inside ordinary YAML must not reclassify it"
        );
        let no_guid = "fileFormatVersion: 2\nsettings:\n  a: 1\n";
        assert_ne!(sniff_str(no_guid, "x.meta"), Family::UnityMeta);
    }

    #[test]
    fn bvh_is_detected_by_hierarchy_root_header() {
        let bvh = "HIERARCHY\nROOT Hips\n{\n  OFFSET 0 90 0\n  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n}\nMOTION\nFrames: 2\nFrame Time: 0.033\n1 2 3\n4 5 6\n";
        assert_eq!(sniff_str(bvh, "clip.bvh"), Family::Bvh);
        assert_eq!(
            sniff_str(bvh, "clip.txt"),
            Family::Bvh,
            "content decides, never the extension"
        );
        let not_bvh = "HIERARCHY\nof needs (Maslow):\n- physiological\n- safety\n";
        assert_ne!(sniff_str(not_bvh, "notes.txt"), Family::Bvh);
    }

    #[test]
    fn plain_yaml_without_the_unity_tag_stays_yaml() {
        let plain = "%YAML 1.2\n---\nkey: value\nother: 1\nnested:\n  a: 2\n";
        assert_ne!(sniff_str(plain, "doc.yaml"), Family::UnityYaml);
    }

    /// Regression: PSD image data decoded via lossy windows-1252 passed the
    /// NUL/control-char heuristics and classified as txt-prose, shredding a
    /// multi-MB texture into thousands of junk prose records (a 4 MB blob
    /// yields ~2,048 sections). Sectioning streams, so the cost is record
    /// count, not RAM. Media magic bytes must win before any text heuristic.
    #[test]
    fn media_containers_are_binary_by_magic_not_heuristics() {
        for (name, head, kind) in [
            ("t.psd", &b"8BPS\x00\x01"[..], "psd"),
            ("t.tif", &b"II*\x00\x08\x00"[..], "tiff"),
            ("t.tif2", &b"MM\x00*\x00\x08"[..], "tiff"),
            ("t.wav", &b"RIFF\x24\x08\x00\x00WAVE"[..], "riff"),
            ("t.ogg", &b"OggS\x00\x02"[..], "ogg"),
            ("t.flac", &b"fLaC\x00\x00\x00\x22"[..], "flac"),
            ("t.mp3", &b"ID3\x03\x00\x00\x00\x00\x0f\x76"[..], "mp3"),
            // The REAL 23-byte binary-FBX header: the 18 letters, two spaces,
            // NUL, 0x1A, 0x00. The previous fixture stopped at the NUL, which
            // is not a header any Autodesk tool emits and which no longer
            // satisfies `fbx_header`.
            ("t.fbx", &b"Kaydara FBX Binary  \x00\x1a\x00"[..], "fbx"),
        ] {
            let mut bytes = head.to_vec();
            // A printable tail that WOULD pass the prose heuristics.
            bytes.extend(b"lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20));
            let sn = sniff_bytes(&bytes, Path::new(name), Path::new(name), false).unwrap();
            assert_eq!(sn.family, Family::Binary, "{name} must be binary");
            assert_eq!(
                sn.binary_kind.as_deref(),
                Some(kind),
                "{name} must be recognised as {kind}, not fall through to the \
                 heuristics and land on `unknown`"
            );
        }
    }

    /// Regression: the printable-ASCII signatures added by this branch matched
    /// TEXT. Measured through `sniff()` on `ca4d75a` vs this branch with
    /// identical fixtures, a CSV whose first column header is `ID3` went `Csv`
    /// -> `Binary`, and prose whose first word is `RIFF`, `OggS`, `fLaC`,
    /// `8BPS` or `Kaydara FBX Binary` went `TxtProse` -> `Binary`.
    /// `scan_file` turns `Family::Binary` into "junk: binary content (...)",
    /// so each of those files stopped being indexed at all.
    ///
    /// The FBX case was missed in round 2 and found in review: it was the one
    /// signature in the table still using `accept`, and at 18 printable
    /// characters it is the likeliest of all of them to open a real sentence
    /// — in a Unity/3D-asset corpus above all, which is this PR's target.
    ///
    /// The true positives above must keep passing, which is the whole point:
    /// the signature is necessary, it is just not sufficient.
    #[test]
    fn a_printable_ascii_signature_alone_does_not_make_a_file_binary() {
        let csv = b"ID3,name,value\n1,alpha,2\n3,beta,4\n5,gamma,6\n7,delta,8\n";
        assert_eq!(
            sniff_bytes(csv, Path::new("t.csv"), Path::new("t.csv"), false)
                .unwrap()
                .family,
            Family::Csv,
            "a column header may legitimately be the three letters ID3"
        );
        for (label, opener) in [
            (
                "riff",
                "RIFF is a container format used by WAV files. It stores chunks. ",
            ),
            (
                "oggs",
                "OggS pages carry the packets of an Ogg stream in order. ",
            ),
            (
                "flac",
                "fLaC is the four byte magic of a FLAC audio stream header. ",
            ),
            (
                "psd",
                "8BPS is the magic of an Adobe Photoshop document header. ",
            ),
            (
                "fbx",
                "Kaydara FBX Binary is the 20-byte magic that opens every binary \
                 FBX file exported by Autodesk tools. ",
            ),
            // The DOUBLE-space variant is the dangerous one and was previously
            // only measured by hand, never pinned. `fbx_header` requires the
            // real 23-byte header `Kaydara FBX Binary  \x00\x1a\x00`, and the
            // two spaces ARE part of it — so this sentence satisfies 20 of
            // those 23 bytes and is refused only at offset 20, where the
            // header needs `\x00` and prose has a letter. The one-space
            // fixture above is refused one byte earlier, at offset 19. Both
            // match the 18-byte table entry itself in full; the qualifier is
            // the only thing that keeps either of them out of `Family::Binary`.
            (
                "fbx-two-space",
                "Kaydara FBX Binary  is followed by a NUL and 0x1a in the real \
                 header, which is what this note is about. ",
            ),
        ] {
            let text = opener.repeat(30);
            let sn = sniff_bytes(
                text.as_bytes(),
                Path::new("notes.txt"),
                Path::new("notes.txt"),
                false,
            )
            .unwrap();
            assert_ne!(
                sn.family,
                Family::Binary,
                "{label}: prose that opens with the signature word is still prose"
            );
        }
    }

    /// TGA is the format the removed byte-statistics guard existed for: it has
    /// no magic number, so a raw texture reaches the text heuristics on its own
    /// bytes. It is caught on the structure of its 18-byte header instead.
    #[test]
    fn a_raw_tga_texture_is_binary_by_header_structure() {
        // id_len=0, no colour map, uncompressed true-colour, 64x64, 24bpp.
        let mut tga: Vec<u8> = vec![0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 64, 0, 64, 0, 24, 0];
        tga.extend((0..8192u32).map(|i| (0x80 + (i * 37) % 0x7f) as u8));
        let sn = sniff_bytes(
            &tga,
            Path::new("texture.tga"),
            Path::new("texture.tga"),
            false,
        )
        .unwrap();
        assert_eq!(sn.family, Family::Binary, "a real TGA header must be seen");
        assert_eq!(sn.binary_kind.as_deref(), Some("tga"));

        // And the constraint must be tight enough that text never satisfies
        // it. Every one of these is >= 18 bytes, so length is not what saves
        // them.
        for (label, text) in [
            (
                "prose",
                "The quick brown fox jumps over the lazy dog again.",
            ),
            ("csv", "id,name,value\n1,alpha,2\n3,beta,4\n"),
            ("json", "{\"id\": 1, \"name\": \"alpha\", \"value\": 2}"),
            ("code", "fn main() { println!(\"hello, world\"); }"),
            ("yaml", "name: alpha\nvalue: 2\nnested:\n  a: 1\n"),
        ] {
            assert!(text.len() >= 18, "{label}: fixture too short to prove it");
            assert!(
                !looks_like_tga_header(text.as_bytes()),
                "{label}: text must not satisfy the TGA header constraints"
            );
        }
    }

    /// Whitespace density must NOT be used to junk text. This pins the
    /// counter-examples that make the rejected guard unsafe: a long run of one
    /// ASCII letter (the shape of this repo's own 65,537-byte resume-key
    /// fixture), and a base64 blob. Both are >4 KiB with zero whitespace, and
    /// both are text.
    #[test]
    fn whitespace_free_ascii_text_is_not_junked_as_binary() {
        let mut repeated = "x".repeat(65_536);
        repeated.push('b');
        let b64: String = std::iter::repeat_n("QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo", 300)
            .collect::<Vec<_>>()
            .join("");
        for (label, text) in [("repeated-letter", &repeated), ("base64", &b64)] {
            assert!(text.chars().filter(|c| c.is_whitespace()).count() == 0);
            let sn = sniff_bytes(
                text.as_bytes(),
                Path::new("blob.txt"),
                Path::new("blob.txt"),
                false,
            )
            .unwrap();
            assert_ne!(
                sn.family,
                Family::Binary,
                "{label}: whitespace-free ASCII is still text"
            );
        }
        // Real prose is unaffected either way.
        let prose = "The quick brown fox jumps over the lazy dog. ".repeat(200);
        let sn = sniff_bytes(
            prose.as_bytes(),
            Path::new("note.txt"),
            Path::new("note.txt"),
            false,
        )
        .unwrap();
        assert_ne!(sn.family, Family::Binary, "real prose must stay text");
    }

    /// Regression: a whitespace-density guard judged every script by a rule
    /// that only holds for space-delimited ones. `nonblank` is built from
    /// `text.lines()`, so newlines are already gone and only INTRA-LINE
    /// whitespace counts — which CJK/Thai/Lao/Khmer/Burmese prose does not
    /// have. Every such document over ~4 KB became `Family::Binary` and was
    /// junked as "binary content (unknown)", in a Unity PR, for users with no
    /// Unity project. Both original tests used Latin prose and ASCII soup, so
    /// neither could see it. The guard is gone; this pins the outcome so it
    /// cannot come back in another form.
    #[test]
    fn scriptio_continua_prose_is_not_mistaken_for_binary_soup() {
        // Each sample is >= 4096 chars (the old guard's gate) and has NO
        // spaces, exactly like the real documents that were being junked.
        for (label, unit) in [
            ("chinese", "本文档描述了系统的架构设计与实现细节。"),
            (
                "japanese",
                "この文書はシステムの設計と実装について説明します。",
            ),
            ("korean", "이문서는시스템설계와구현에대해설명합니다"),
            ("thai", "เอกสารนี้อธิบายการออกแบบและการใช้งานของระบบ"),
        ] {
            let text = unit.repeat(4096 / unit.chars().count() + 2);
            assert!(
                text.chars().count() >= 4096,
                "{label}: sample must clear the 4096-char gate"
            );
            let ws = text.chars().filter(|c| c.is_whitespace()).count();
            assert!(
                ws * 20 < text.chars().count(),
                "{label}: sample must be below the 5% whitespace ratio, else \
                 it would have passed the old guard for the wrong reason"
            );
            let sn = sniff_bytes(
                text.as_bytes(),
                Path::new("notes.txt"),
                Path::new("notes.txt"),
                false,
            )
            .unwrap();
            assert_ne!(
                sn.family,
                Family::Binary,
                "{label}: scriptio-continua prose must not be junked as binary"
            );
        }
    }

    /// Classify a byte buffer through the REAL read path: a file on disk, read
    /// by `sniff()`, which sees only `read_prefix(path, gzip, 8192)`.
    ///
    /// Every legacy-encoding regression below has to go through this and not
    /// through `sniff_bytes` with the whole buffer. The escape hatch that was
    /// supposed to protect legacy CJK required a LOSSLESS trial decode, and a
    /// double-byte character straddling the 8192-byte cut makes every trial
    /// decode fail — so a test that hands over the complete buffer cannot
    /// observe half of the bug it is written for.
    fn sniff_file(bytes: &[u8], name: &str) -> Family {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        sniff(&path).unwrap().family
    }

    /// #2732: the extension decides a component, not its leading `<template>`;
    /// the same bytes in a `.xml` file are still XML.
    #[test]
    fn a_vue_or_svelte_component_is_code_not_xml() {
        let src = b"<template>\n  <p>{{ msg }}</p>\n</template>\n<script>\nexport default { data() { return { msg: 'x' } } }\n</script>\n";
        assert_eq!(sniff_file(src, "App.vue"), Family::Code);
        assert_eq!(sniff_file(src, "App.svelte"), Family::Code);
        assert_eq!(sniff_file(src, "App.xml"), Family::Xml);
    }

    /// Regression (round 2): a guard on "lossy windows-1252 AND over 30%
    /// non-ASCII" is not a test for pixel data, it is a test for "not written
    /// in Latin script". windows-1252 is the fallback EVERY legacy 8-bit
    /// codepage decodes through.
    ///
    /// Measured through `sniff()` with these exact fixtures: on `ca4d75a` all
    /// five are `TxtProse`; with the guard present all five are `Binary`, and
    /// `scan_file` turns that into "junk: binary content (unknown)".
    ///
    /// The assertion is deliberately only "not binary" — this crate still
    /// decodes the bytes as windows-1252 and still produces mojibake, because
    /// telling legacy codepages apart needs a statistical language model it
    /// does not have. Mojibake that is INDEXED beats prose that is deleted.
    #[test]
    fn legacy_single_byte_prose_is_not_junked_by_the_real_read_path() {
        for (label, enc, unit) in [
            (
                "windows-1251-ru",
                encoding_rs::WINDOWS_1251,
                "Этот документ описывает архитектуру системы и детали реализации. ",
            ),
            (
                "koi8-r-ru",
                encoding_rs::KOI8_R,
                "Этот документ описывает архитектуру системы и детали реализации. ",
            ),
            (
                "windows-1253-el",
                encoding_rs::WINDOWS_1253,
                "Το έγγραφο αυτό περιγράφει την αρχιτεκτονική του συστήματος. ",
            ),
            (
                "windows-1255-he",
                encoding_rs::WINDOWS_1255,
                "מסמך זה מתאר את ארכיטקטורת המערכת ואת פרטי היישום שלה. ",
            ),
            (
                "windows-1256-ar",
                encoding_rs::WINDOWS_1256,
                "تصف هذه الوثيقة بنية النظام وتفاصيل تنفيذه بشكل كامل. ",
            ),
        ] {
            let text = unit.repeat(200);
            let (bytes, _, had_errors) = enc.encode(&text);
            assert!(!had_errors, "{label}: fixture must encode cleanly");
            assert!(
                std::str::from_utf8(&bytes).is_err(),
                "{label}: fixture must not be valid UTF-8, or it proves nothing"
            );
            assert!(
                bytes.len() > 8192,
                "{label}: fixture must exceed the sniff prefix"
            );
            assert_ne!(
                sniff_file(&bytes, "doc.txt"),
                Family::Binary,
                "{label}: legacy-encoded prose must not be junked as binary"
            );
        }
    }

    /// Regression (round 2): the legacy-CJK escape hatch was alignment
    /// dependent. `sniff()` classifies from the first 8192 bytes only, so a
    /// double-byte character split by that cut made the trial decode report
    /// `had_errors` and the rescue declined. Measured on the branch that
    /// carried it: the SAME Shift-JIS document was `TxtProse` at byte pads 0
    /// and 2 and `Binary` at pads 1 and 3 — a coin flip per file.
    ///
    /// Sweeping the alignment is the point of this test; a single-length
    /// fixture passes half the time by luck.
    #[test]
    fn legacy_cjk_prose_survives_every_prefix_alignment() {
        for (label, enc, unit) in [
            (
                "shift_jis",
                encoding_rs::SHIFT_JIS,
                "この文書はシステムの設計と実装について詳しく説明します。",
            ),
            (
                "gbk",
                encoding_rs::GBK,
                "本文档描述了系统的架构设计与实现。",
            ),
            (
                "big5",
                encoding_rs::BIG5,
                "本文件描述系統的架構設計與實作。",
            ),
            (
                "euc-kr",
                encoding_rs::EUC_KR,
                "이문서는시스템의설계와구현을설명합니다",
            ),
        ] {
            let text = unit.repeat(400);
            let (body, _, had_errors) = enc.encode(&text);
            assert!(!had_errors, "{label}: fixture must encode cleanly");
            assert!(
                body.len() > 8192,
                "{label}: fixture must exceed the sniff prefix, or alignment \
                 cannot matter"
            );
            for pad in 0..4usize {
                let mut bytes = vec![b'a'; pad];
                bytes.extend_from_slice(&body);
                assert_ne!(
                    sniff_file(&bytes, "doc.txt"),
                    Family::Binary,
                    "{label}: junked at byte-offset pad {pad}"
                );
            }
        }
    }

    /// Regression (round 2): a realistic Japanese technical document is not
    /// 100% ideographs — it is prose around ASCII code fences, identifiers and
    /// URLs. That shape sat under the 30% scriptio-continua threshold the
    /// rescue needed while sitting over the 30% non-ASCII threshold the guard
    /// junked on, so the ordinary shape of real CJK documentation was the case
    /// that lost. Measured: `TxtLines` on `ca4d75a`, `Binary` on the branch,
    /// at both 13 KB and 67 KB.
    #[test]
    fn mixed_script_documentation_is_not_junked() {
        let unit = "この関数は入力データを検証してから処理を実行し、結果を呼び出し元に返します。\n\
                    エラーが発生した場合は、詳細な理由を含む診断情報を記録します。\n\
                    ```\nfn process(d: &[u8]) -> Result<Vec<u8>, ProcessError> {\n    \
                    let checked = validate(d)?;\n    Ok(checked.to_vec())\n}\n```\n\
                    See docs/process.md and the API reference for the full parameter list.\n";
        let ideographic =
            unit.chars().filter(|c| !c.is_ascii()).count() * 100 / unit.chars().count().max(1);
        assert!(
            (20..30).contains(&ideographic),
            "fixture must sit in the band that loses — between the rescue's \
             30% ideograph floor and the guard's 30% non-ASCII ceiling; got \
             {ideographic}%"
        );
        for reps in [40usize, 200] {
            let doc = unit.repeat(reps);
            let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode(&doc);
            assert_ne!(
                sniff_file(&bytes, "doc.txt"),
                Family::Binary,
                "mixed Japanese/ASCII documentation ({} bytes) must not be junked",
                bytes.len()
            );
        }
    }

    /// Accented European prose is the case the removed guard claimed to be
    /// safe for. It must stay safe now that the guard is gone.
    #[test]
    fn european_windows_1252_prose_is_still_prose() {
        let text = "Le système décrit ici gère les données réservées à \
                    l'opérateur, prêtes à être exportées. ";
        let long = text.repeat(200);
        let (bytes, _, _) = encoding_rs::WINDOWS_1252.encode(&long);
        assert!(std::str::from_utf8(&bytes).is_err());
        let (_, enc) = decode(&bytes);
        assert_eq!(enc, WINDOWS_1252_LOSSY, "must stay windows-1252");
        assert_ne!(
            sniff_file(&bytes, "note.txt"),
            Family::Binary,
            "accented prose is still prose"
        );
    }

    #[test]
    fn binary_serialized_unity_assets_stay_binary() {
        let mut bytes = b"UnityFS\x00\x00\x00\x00\x08".to_vec();
        bytes.extend(std::iter::repeat_n(0u8, 64));
        let sn = sniff_bytes(
            &bytes,
            Path::new("scene.unity"),
            Path::new("scene.unity"),
            false,
        )
        .unwrap();
        assert_eq!(sn.family, Family::Binary);
    }
}

/// Regression for #379/#380: `GIF8` and `BM` were the last two printable-ASCII
/// signatures in `MAGIC_TABLE` taken on faith, so text beginning with those
/// characters was classified `Family::Binary` and `scan_file` junked it as
/// "binary content (gif)" / "(bmp)" — never indexed, with a wrong reason. The
/// reported case is a CSV whose first column header is `BMW`.
///
/// Before this module's fix, `gif8_and_bm_are_still_taken_on_faith` pinned the
/// wrong answers here on purpose. These tests are its replacement: they assert
/// the right answer for the same fixtures, keep the true positives, and add a
/// walk of `MAGIC_TABLE` so the *class* of defect cannot come back by way of a
/// new row.
#[cfg(test)]
mod printable_magic_tests {
    use super::*;

    fn sniff_str(text: &str, name: &str) -> Sniffed {
        let p = Path::new(name);
        sniff_bytes(text.as_bytes(), p, p, false).unwrap()
    }

    /// The issue's own three fixtures, plus the CSV shape it calls out. `ID3`
    /// is included because it was already correct and must stay correct.
    #[test]
    fn text_that_opens_with_gif8_or_bm_is_text() {
        for (label, text, name, want) in [
            (
                "cars-csv",
                "BMW,model,year\nX5,SUV,2024\n330i,sedan,2023\nM3,coupe,2022\niX,SUV,2025\n"
                    .to_string(),
                "cars.csv",
                Family::Csv,
            ),
            (
                "bmi-csv",
                "BMI,height_cm,weight_kg\n22.1,180,71\n25.6,165,70\n19.8,171,58\n27.3,178,86\n"
                    .to_string(),
                "health.csv",
                Family::Csv,
            ),
            (
                "gif8-csv",
                "GIF8,name,value\n1,alpha,2\n3,beta,4\n5,gamma,6\n7,delta,8\n".to_string(),
                "t.csv",
                Family::Csv,
            ),
            (
                "gif-notes",
                "GIF89a is the header format used by the GIF image standard. ".repeat(30),
                "gif-notes.txt",
                Family::TxtProse,
            ),
            (
                "gif87a-notes",
                "GIF87a was the first version of the format, published in 1987. ".repeat(30),
                "gif87.txt",
                Family::TxtProse,
            ),
            (
                "gif8-prose",
                "GIF8 is the four byte magic that opens a GIF image file. ".repeat(30),
                "notes.txt",
                Family::TxtProse,
            ),
            (
                "bm-prose",
                "BM is the two byte magic that opens a Windows bitmap file. ".repeat(30),
                "notes.txt",
                Family::TxtProse,
            ),
            (
                "id3-notes",
                "ID3 tags are metadata containers embedded in MP3 files. ".repeat(30),
                "id3-notes.txt",
                Family::TxtProse,
            ),
        ] {
            let sn = sniff_str(&text, name);
            assert_ne!(
                sn.family,
                Family::Binary,
                "{label}: text opening with a printable signature was junked as \
                 {:?}",
                sn.binary_kind
            );
            assert_eq!(sn.family, want, "{label}: wrong family");
        }
    }

    /// The signature is necessary, it is just not sufficient — real bitmaps and
    /// real GIFs must still be caught by magic, before any text heuristic, or
    /// the fix has simply moved the damage (a multi-MB image sectioned into
    /// thousands of prose records, which is what the magic table exists to
    /// prevent).
    #[test]
    fn real_bitmaps_and_gifs_are_still_binary_by_magic() {
        // 2x2 24bpp BMP: BITMAPFILEHEADER (14) + BITMAPINFOHEADER (40).
        let mut bmp: Vec<u8> = b"BM".to_vec();
        bmp.extend_from_slice(&70u32.to_le_bytes()); // bfSize
        bmp.extend_from_slice(&[0, 0, 0, 0]); // bfReserved1/2
        bmp.extend_from_slice(&54u32.to_le_bytes()); // bfOffBits
        bmp.extend_from_slice(&40u32.to_le_bytes()); // biSize
        bmp.extend_from_slice(&2i32.to_le_bytes()); // biWidth
        bmp.extend_from_slice(&2i32.to_le_bytes()); // biHeight
        bmp.extend_from_slice(&[1, 0, 24, 0]); // planes, bpp
        bmp.extend(std::iter::repeat_n(0u8, 24));
        // A printable tail that WOULD pass the prose heuristics.
        bmp.extend(b"lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20));

        // BITMAPCOREHEADER is the other end of the range that exists.
        let mut bmp_core: Vec<u8> = b"BM".to_vec();
        bmp_core.extend_from_slice(&38u32.to_le_bytes());
        bmp_core.extend_from_slice(&[0, 0, 0, 0]);
        bmp_core.extend_from_slice(&26u32.to_le_bytes()); // 14 + 12
        bmp_core.extend_from_slice(&12u32.to_le_bytes()); // BITMAPCOREHEADER
        bmp_core.extend_from_slice(&[2, 0, 2, 0, 1, 0, 24, 0]);
        bmp_core.extend(b"lorem ipsum dolor sit amet, consectetur adipiscing. ".repeat(20));

        // GIF89a, 4x4, global colour table of 2 entries, then a Graphic Control
        // extension — introducer 0x21, label 0xF9.
        let mut gif: Vec<u8> = b"GIF89a".to_vec();
        gif.extend_from_slice(&4u16.to_le_bytes()); // width
        gif.extend_from_slice(&4u16.to_le_bytes()); // height
        gif.push(0x80); // GCT present, 2 entries
        gif.push(0); // background colour index
        gif.push(0); // pixel aspect ratio
        gif.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]); // GCT
                                                             // Graphic Control Extension: the spec fixes the block size at 4.
                                                             // Round 1 stopped at the label, which is why prose carrying a
                                                             // windows-1252 0xF9 satisfied it (#379).
        gif.extend_from_slice(&[0x21, 0xf9, 0x04]);
        gif.extend(b"lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20));

        // GIF87a with no global colour table, opening straight on an Image
        // Descriptor: introducer 0x2C, then left/top/width/height/packed for a
        // frame that fills the 16x16 canvas.
        let mut gif87: Vec<u8> = b"GIF87a".to_vec();
        // GCT flag set (2 entries): a frame with no Local Colour Table has to
        // borrow the global one, and a GIF carrying neither has no palette to
        // decode against.
        gif87.extend_from_slice(&[16, 0, 16, 0, 0x80, 0, 0]);
        gif87.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]); // GCT
                                                               // Image Descriptor, then the LZW minimum code size that opens the
                                                               // image data — the spec confines it to 2..=8, and it is the field
                                                               // all-ASCII input cannot supply (#379).
        gif87.extend_from_slice(&[0x2c, 0, 0, 0, 0, 16, 0, 16, 0, 0, 0x02]);
        gif87.extend(b"lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20));

        for (name, bytes, kind) in [
            ("t.bmp", bmp, "bmp"),
            ("core.bmp", bmp_core, "bmp"),
            ("t.gif", gif, "gif"),
            ("t87.gif", gif87, "gif"),
        ] {
            let p = Path::new(name);
            let sn = sniff_bytes(&bytes, p, p, false).unwrap();
            assert_eq!(sn.family, Family::Binary, "{name} must be binary");
            assert_eq!(
                sn.binary_kind.as_deref(),
                Some(kind),
                "{name} must be recognised as {kind} by magic, not fall through \
                 to the heuristics"
            );
        }
    }

    /// A printable body the text heuristics WOULD accept: no NULs and no
    /// control characters, so a fixture carrying it reaches `TxtProse` the
    /// moment its qualifier declines. That is what makes the tests below true
    /// negatives rather than restatements of the NUL ratio check — a colour
    /// table or a pixel array full of zeroes would be caught by the heuristics
    /// even with the magic row deleted, and would prove nothing.
    fn printable_payload(n: usize) -> Vec<u8> {
        b"lorem ipsum dolor sit amet, consectetur adipiscing elit. "
            .repeat(n)
            .to_vec()
    }

    /// True negatives for the regression round 1 of #379 shipped: real GIF
    /// header shapes that the "Pixel Aspect Ratio and Background Colour Index
    /// must be zero" qualifier REFUSED, sending a real image down the text
    /// path to be sectioned into prose records.
    ///
    /// Both shapes are transcribed from real files on the build machine, not
    /// invented — which is the point, since
    /// `real_bitmaps_and_gifs_are_still_binary_by_magic` builds ideal headers
    /// and therefore could not see this class at all:
    ///
    ///   * `docs/media/demo.gif`, this repository's own 3.27 MB demo:
    ///     720x450, packed `0xF7`, background `0xFF`, **aspect `0x31`**, a
    ///     768-byte global colour table, then the `0x21 0xFF` NETSCAPE2.0
    ///     application extension that every animated GIF carries. `0x31` is
    ///     not corruption, it is the spec's encoding of a 1:1 pixel ratio:
    ///     `(49 + 15) / 64 = 1.0`.
    ///   * a 92 KB screen capture with the **GCT flag clear and background
    ///     index 255**, which the spec says should be 0 when no table is
    ///     declared and which real encoders write anyway.
    ///
    /// Two things about the assertion are deliberate. The bodies are printable
    /// (see `printable_payload`), so a refused fixture sniffs `TxtProse` — the
    /// cue for `extract` to turn an image into records — rather than being
    /// rescued by the control-character heuristic and quietly proving nothing.
    /// And the expectation is `Some("gif")`, not merely `Family::Binary`,
    /// because that heuristic is luck, not a fallback: across the 147 real
    /// GIFs measured it clears the 10% threshold by as little as 0.14 points,
    /// and two of them sit under it at 9.39% and 9.78%.
    #[test]
    fn real_gif_shapes_the_aspect_ratio_rule_refused() {
        // demo.gif: GCT present and full size, non-zero background AND aspect.
        let mut animated: Vec<u8> = b"GIF89a".to_vec();
        animated.extend_from_slice(&720u16.to_le_bytes());
        animated.extend_from_slice(&450u16.to_le_bytes());
        animated.push(0xf7); // GCT present, 256 entries -> 768 bytes
        animated.push(0xff); // background colour index
        animated.push(0x31); // pixel aspect ratio: 1:1, NOT "unspecified"
        animated.extend(printable_payload(14).into_iter().take(768));
        // NETSCAPE2.0 loop extension. Application Extension block size is
        // fixed at 11 by the spec ("NETSCAPE" + "2.0").
        animated.extend_from_slice(&[0x21, 0xff, 0x0b]);
        animated.extend(printable_payload(20));
        assert_eq!(animated[781], 0x21, "the first block must land at 13 + 768");

        // screen capture: GCT flag clear, background index still 255.
        let mut no_table: Vec<u8> = b"GIF89a".to_vec();
        no_table.extend_from_slice(&2184u16.to_le_bytes());
        no_table.extend_from_slice(&1280u16.to_le_bytes());
        no_table.push(0x70); // GCT flag CLEAR
        no_table.push(0xff); // background colour index, spec says 0
        no_table.push(0x00);
        no_table.extend_from_slice(&[0x21, 0xff, 0x0b]);
        no_table.extend(printable_payload(20));

        for (label, bytes) in [("animated-loop", animated), ("no-global-table", no_table)] {
            let p = Path::new("capture.gif");
            let sn = sniff_bytes(&bytes, p, p, false).unwrap();
            assert_eq!(
                (sn.family, sn.binary_kind.as_deref()),
                (Family::Binary, Some("gif")),
                "{label}: a real GIF header was refused by its qualifier and \
                 fell through to the text heuristics as {:?}/{:?} — this is \
                 #379 inverted, an image turned into prose records",
                sn.family,
                sn.binary_kind
            );
        }
    }

    /// The same true negative for BMP. `bfReserved1/2` are specified as zero,
    /// but a bitmap converted from a CUR or ICO carries the cursor hot-spot
    /// there; OS/2 2.x BITMAPCOREHEADER2 is legally any size in `16..=64`,
    /// while the closed set round 1 used admitted only five of those 49.
    /// Bodies are printable, so a refusal here means `TxtProse`, not a lucky
    /// save by the control-character ratio.
    #[test]
    fn real_bmp_shapes_the_closed_set_refused() {
        fn bmp(dib: u32, reserved: [u8; 4], bits: u16) -> Vec<u8> {
            let mut v: Vec<u8> = b"BM".to_vec();
            v.extend_from_slice(&(14 + dib + 1024).to_le_bytes()); // bfSize
            v.extend_from_slice(&reserved);
            v.extend_from_slice(&(14 + dib + 1024).to_le_bytes()); // bfOffBits
            v.extend_from_slice(&dib.to_le_bytes());
            v.extend_from_slice(&256i32.to_le_bytes()); // width
            v.extend_from_slice(&256i32.to_le_bytes()); // height
            v.extend_from_slice(&1u16.to_le_bytes()); // colour planes
            v.extend_from_slice(&bits.to_le_bytes());
            v.extend(printable_payload(40).into_iter().take(dib as usize - 16));
            v.extend(printable_payload(40));
            v
        }

        for (label, bytes) in [
            // Converted from a cursor: hot-spot coordinates in bfReserved1/2.
            ("cur-hotspot", bmp(40, [16, 0, 16, 0], 8)),
            // OS/2 2.x BITMAPCOREHEADER2, truncated to 24 and 44 bytes — both
            // legal, neither in the closed set round 1 shipped.
            ("os2-dib-24", bmp(24, [0, 0, 0, 0], 8)),
            ("os2-dib-44", bmp(44, [0, 0, 0, 0], 24)),
        ] {
            let p = Path::new("logo.bmp");
            let sn = sniff_bytes(&bytes, p, p, false).unwrap();
            assert_eq!(
                (sn.family, sn.binary_kind.as_deref()),
                (Family::Binary, Some("bmp")),
                "{label}: a real BMP header was refused by its qualifier and \
                 fell through to the text heuristics as {:?}/{:?}",
                sn.family,
                sn.binary_kind
            );
        }
    }

    /// The third instance of the same shape, found by sweeping the build
    /// machine while checking the GIF rule: `riff_form`'s closed set of FORM
    /// types listed `ANI `, which is the animated-cursor file EXTENSION and
    /// not its FORM type. The FORM type is `ACON`, and all 12 real `.ani`
    /// files here were refused. They still reached `Family::Binary` through
    /// the heuristics — 13.68% and 15.72% control characters against a 10%
    /// threshold, and one at 90.99% NULs — so the measured cost was the
    /// specific `binary_kind`, not records; the margin is the same kind of
    /// luck the GIF rule was relying on.
    #[test]
    fn a_riff_form_type_is_the_form_not_the_extension() {
        let mut ani: Vec<u8> = b"RIFF".to_vec();
        ani.extend_from_slice(&4096u32.to_le_bytes());
        ani.extend_from_slice(b"ACON");
        ani.extend(printable_payload(20));
        let p = Path::new("wait.ani");
        let sn = sniff_bytes(&ani, p, p, false).unwrap();
        assert_eq!(
            (sn.family, sn.binary_kind.as_deref()),
            (Family::Binary, Some("riff")),
            "an animated cursor declares FORM type ACON; `ANI ` is the \
             extension and no encoder writes it into the container"
        );
    }
    /// The third must-fix from the round-2 verification: the palette check is a
    /// single-bit test on a byte that in text is a character. Bit 7 is clear for
    /// 7-bit ASCII — which is why the round-2 ASCII fixtures passed — but SET
    /// for every CP1252 accented letter and every UTF-8 lead byte, so the gate
    /// stood open for exactly the scripts this repository has junked before
    /// (the #378 reland silently dropped CJK, Cyrillic, Greek, Hebrew and
    /// Arabic documents over ~4 KB).
    ///
    /// The palette bit is not what separates text from images. The LZW minimum
    /// code size is.
    #[test]
    fn accented_and_multibyte_text_is_not_junked_through_the_image_descriptor() {
        let latin1 = |s: &str, n: usize| -> Vec<u8> {
            s.repeat(n).chars().map(|c| c as u32 as u8).collect()
        };
        let cases: [(&str, Vec<u8>); 3] = [
            (
                "cp1252-spanish-csv",
                latin1(
                    "GIF89a está en desuso hoy,1 2 3 4 5\nformato,anio,notas\n",
                    30,
                ),
            ),
            (
                "cp1252-french-csv",
                latin1("GIF89a créé en 1987, puis,1 2 3 4 5\nligne,a,b,c\n", 40),
            ),
            (
                "ascii-csv-newline-at-the-lzw-offset",
                "GIF89a format,1 2 3 4 5\nrow,a,b,c,d\n"
                    .repeat(60)
                    .into_bytes(),
            ),
        ];
        for (label, bytes) in &cases {
            let p = Path::new("notes.txt");
            let sn = sniff_bytes(bytes, p, p, false).unwrap();
            assert_ne!(
                sn.family,
                Family::Binary,
                "{label}: text junked as {:?} — the image-descriptor path is still open (#379)",
                sn.binary_kind
            );
        }
    }

    /// The Comment-extension arm, which round 2 of #379 added and which an
    /// independent verification then broke real images with. It is the only
    /// branch here carrying a loop, so it is the one that needed fixtures and
    /// did not have them.
    ///
    /// The hazard is specific: `sniff` sees only an 8 KiB prefix
    /// (`read_prefix(.., 8192)`), and a GIF comment may be longer than that.
    /// The first attempt treated "the sub-block chain did not terminate inside
    /// the prefix" as evidence of text, so a real, decodable GIF carrying a
    /// licence notice was handed to the prose extractor — #379 with the sign
    /// flipped.
    ///
    /// This fixture is the MAXIMALLY PACKED shape only. Round 3 then read that
    /// property off this very test and shipped it as the rule ("every size seen
    /// is 0xFF"); `a_streamed_comment_chain_is_not_packed_to_255` below is the
    /// corpus answer to that, and the two must be read together.
    #[test]
    fn a_comment_longer_than_the_sniff_prefix_is_still_a_gif() {
        /// GIF89a, 4x4, 2-entry global colour table, opening on a Comment
        /// Extension of `comment_len` bytes, then a minimal image.
        fn comment_gif(comment_len: usize) -> Vec<u8> {
            let mut g: Vec<u8> = b"GIF89a".to_vec();
            g.extend_from_slice(&4u16.to_le_bytes());
            g.extend_from_slice(&4u16.to_le_bytes());
            g.push(0x80); // GCT present, 2 entries
            g.push(0);
            g.push(0);
            g.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]); // GCT
            g.extend_from_slice(&[0x21, 0xfe]); // Comment Extension
            let mut left = comment_len;
            while left > 0 {
                let take = left.min(255);
                g.push(take as u8);
                g.extend(std::iter::repeat_n(b'D', take));
                left -= take;
            }
            g.push(0x00); // block terminator
            g.extend_from_slice(&[0x2c, 0, 0, 0, 0, 4, 0, 4, 0, 0, 0x02]);
            g
        }

        // The last entry outruns `GIF_PREFIX`, so it exercises the arm that
        // decides on how the buffer ran out rather than on the terminator.
        for len in [
            13usize,
            255,
            300,
            4000,
            8_192,
            20_000,
            60_000,
            GIF_PREFIX + 4096,
        ] {
            let g = comment_gif(len);
            // What `sniff` actually gets to see: `sniff_with_name` re-reads a
            // GIF candidate to `GIF_PREFIX`, so this is the whole file or a
            // megabyte of it, never 8 KiB.
            let prefix: Vec<u8> = g.iter().copied().take(GIF_PREFIX).collect();
            let p = Path::new("frame.gif");
            let sn = sniff_bytes(&prefix, p, p, false).unwrap();
            assert_eq!(
                sn.family,
                Family::Binary,
                "comment of {len} B: a real GIF was refused and would be handed \
                 to the prose extractor — this is #379 inverted"
            );
            assert_eq!(sn.binary_kind.as_deref(), Some("gif"), "comment of {len} B");
        }
    }

    /// GIF89a, `canvas` px square, 2-entry global colour table, then a Comment
    /// Extension whose sub-blocks are `sizes` cycled until the chain outruns
    /// the GIF read budget. Returns exactly what `read_prefix` would hand
    /// `sniff_bytes` for such a file — `GIF_PREFIX` bytes and no more.
    fn streamed_comment_prefix(canvas: u16, sizes: &[u8]) -> Vec<u8> {
        let mut g: Vec<u8> = b"GIF89a".to_vec();
        g.extend_from_slice(&canvas.to_le_bytes());
        g.extend_from_slice(&canvas.to_le_bytes());
        g.push(0x80); // GCT present, 2 entries
        g.push(0);
        g.push(0);
        g.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]); // GCT
        g.extend_from_slice(&[0x21, 0xfe]); // Comment Extension
        for &n in sizes.iter().cycle() {
            if g.len() > GIF_PREFIX + 512 {
                break;
            }
            g.push(n);
            g.extend(std::iter::repeat_n(b'D', usize::from(n)));
        }
        g.truncate(GIF_PREFIX);
        g
    }

    /// Round 3's rule — "a chain that outruns the prefix is an image only if
    /// every sub-block size seen is 0xFF" — measured against the ground-truth
    /// corpus (939 files; 674 images, each decode-checked with Pillow AND
    /// giflib `DGifSlurp`; 265 text files). It refuses 43 of the 92 images that
    /// reach this arm, and 37 of those are sectioned into prose: 2,524 junk
    /// records out of two and a half real image files.
    ///
    /// The premise is simply not how the encoders write. giflib's streaming
    /// API emits one sub-block per `EGifPutExtensionBlock` call, at the length
    /// the CALLER passed, so the corpus holds chains of 1, 2, 16, 32, 64, 100,
    /// 120, 127, 128, 192, 200 and 250..=254 — `gstream_long_sz064_x160.gif`,
    /// `prior_*_c001.gif` … `prior_*_c254.gif`. ImageMagick writes a first
    /// sub-block at N and the rest at N-1 (`prior_*_imagick_im20k_w200.gif`:
    /// 200, 199, 199, …). Splicing produces alternating 255/10 and 20-then-255
    /// chains. Every size in `1..=255` is legal and all of these decode in both
    /// decoders.
    ///
    /// The sizes below are the ones actually on disk in that corpus, not a
    /// sweep invented here.
    #[test]
    fn a_streamed_comment_chain_is_not_packed_to_255() {
        for (label, sizes) in [
            ("giflib-stream-1", &[1u8][..]),
            ("giflib-stream-2", &[2][..]),
            ("giflib-stream-16", &[16][..]),
            ("giflib-stream-32", &[32][..]),
            ("giflib-stream-64", &[64][..]),
            ("giflib-stream-100", &[100][..]),
            ("giflib-stream-127", &[127][..]),
            ("giflib-stream-128", &[128][..]),
            ("giflib-stream-192", &[192][..]),
            ("giflib-stream-250", &[250][..]),
            ("giflib-stream-254", &[254][..]),
            ("giflib-stream-255", &[255][..]),
            ("imagemagick-200-then-199", &[200, 199, 199, 199][..]),
            ("imagemagick-60-then-59", &[60, 59, 59, 59][..]),
            ("spliced-255-then-10", &[255, 10][..]),
            ("spliced-20-then-255", &[20, 255, 255, 255][..]),
        ] {
            let prefix = streamed_comment_prefix(48, sizes);
            assert_eq!(
                prefix.len(),
                GIF_PREFIX,
                "{label}: fixture must fill the GIF read budget"
            );
            let p = Path::new("frame.gif");
            let sn = sniff_bytes(&prefix, p, p, false).unwrap();
            assert_eq!(
                (sn.family, sn.binary_kind.as_deref()),
                (Family::Binary, Some("gif")),
                "{label}: a real GIF whose comment sub-blocks are not 255 was \
                 refused and handed to the prose extractor — #379 inverted, and \
                 the shape 100% of the real commented GIFs on this machine have"
            );
        }
    }

    /// The empty Comment Extension, `21 FE 00`. giflib writes it whenever a
    /// caller opens a comment and closes it without content
    /// (`EGifPutExtensionLeader(0xFE)` then `EGifPutExtensionTrailer`), and the
    /// corpus holds six such files — all six decode in Pillow AND giflib, and
    /// all six were refused, because the arm's guard was `first != 0` and a
    /// zero first size fell through to `_ => false`.
    ///
    /// Both on-disk shapes are here. `21 FE 00 2C` is the plain one;
    /// `21 FE 00 00 2C` is giflib emitting a zero-length sub-block AND its
    /// trailer, which is why the byte after the terminator is not checked.
    #[test]
    fn an_empty_comment_extension_is_still_a_gif() {
        fn empty_comment_gif(tail: &[u8]) -> Vec<u8> {
            let mut g: Vec<u8> = b"GIF89a".to_vec();
            g.extend_from_slice(&8u16.to_le_bytes());
            g.extend_from_slice(&8u16.to_le_bytes());
            g.push(0x80);
            g.push(0);
            g.push(0);
            g.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]); // GCT
            g.extend_from_slice(&[0x21, 0xfe, 0x00]); // empty comment
            g.extend_from_slice(tail);
            g
        }
        for (label, tail) in [
            (
                "21-fe-00-then-image",
                &[0x2c, 0, 0, 0, 0, 8, 0, 8, 0, 0, 0x02][..],
            ),
            (
                "21-fe-00-00-then-image",
                &[0x00, 0x2c, 0, 0, 0, 0, 8, 0, 8, 0, 0, 0x02][..],
            ),
            ("21-fe-00-then-trailer", &[0x3b][..]),
        ] {
            let bytes = empty_comment_gif(tail);
            let p = Path::new("empty.gif");
            let sn = sniff_bytes(&bytes, p, p, false).unwrap();
            assert_eq!(
                (sn.family, sn.binary_kind.as_deref()),
                (Family::Binary, Some("gif")),
                "{label}: a decodable GIF carrying an empty comment was refused"
            );
        }
    }

    /// The tie-break for an outrunning chain is the canvas, and this is the
    /// fixture that decides HOW it is read. The obvious form — "a canvas
    /// dimension below 8192, which printable ASCII cannot declare" — is
    /// forgeable, because `\t`, `\n` and `\r` are bytes below 0x20 that text
    /// carries all the time: a newline at offset 7 declares a 2680 px width.
    /// Measured through the real `sniff()`: with the bare `< 8192` test these
    /// two files classify `binary (gif)`; with `\t\n\r` excluded they stay
    /// `TxtProse`, which is what they are.
    #[test]
    fn prose_with_a_newline_in_the_canvas_is_not_a_gif() {
        for (label, seven) in [("newline", b'\n'), ("tab", b'\t'), ("cr", b'\r')] {
            let mut prose: Vec<u8> = b"GIF89ax".to_vec(); // 0..=6
            prose.push(seven); // 7: canvas width high byte
            prose.extend_from_slice(b"yze"); // 8,9 height; 10 packed (GCT clear)
            prose.extend_from_slice(b"st"); // 11 background, 12 aspect
            prose.push(b'!'); // 13: Extension introducer
            prose.push(0xfe); // 14: Comment label
            prose.push(b'L'); // 15: first sub-block size, 76
            for _ in 0..400 {
                prose.extend_from_slice(
                    "Le format GIF est tres ancien et reste partout sur le web. ".as_bytes(),
                );
            }
            prose.truncate(8192);
            let p = Path::new("notes.txt");
            let sn = sniff_bytes(&prose, p, p, false).unwrap();
            assert_eq!(
                sn.family,
                Family::TxtProse,
                "{label}: prose was junked as {:?} — this file ends mid-chain, \
                 which is what a text file does and a GIF does not",
                sn.binary_kind
            );
        }
    }

    /// A truncated GIF is still called an image, by the canvas fallback.
    ///
    /// Deliberate, and the reasoning is not that this is harmless. The cost is
    /// paid in the other direction: the canvas disjunct calls a text file an
    /// image whenever it carries the header shape and a sub-0x20 byte at
    /// offset 7 or 9, at any size, which is what
    /// `the_canvas_path_junks_prose_at_any_size_and_the_budget_does_not_bound_it`
    /// pins. That is a good file dropped, and a dropped good file is never
    /// noticed.
    ///
    /// HISTORICAL, and kept because it is the reasoning that lost. Between
    /// `0e5d740` and `12b4a4e` the arm was `prefix.len() >= GIF_PREFIX` alone,
    /// and this paragraph read: "A cut real GIF goes to the prose extractor and
    /// is sectioned into junk records — exactly the harm #379 and #427 were
    /// fighting, with the sign flipped. It is preferred anyway because a
    /// truncated GIF is a broken file that no decoder accepts, while the
    /// alternative (answer "image" on a short buffer, round 2's rejected
    /// `true`) silently drops 10 good corpus text files."
    ///
    /// `12b4a4e` restored the canvas disjunct and inverted that answer. It
    /// changed this doc's summary line and the assertion below from
    /// `Family::TxtProse` to `Family::Binary`, and left the paragraph in place,
    /// describing a rule that no longer existed — through four commits and
    /// seven reviews, including the round that rewrote the identical paragraph
    /// twenty lines above the arm and did not look for its copies.
    ///
    /// The 8192 case is here because the fixtures that used to cover it were
    /// retargeted to `GIF_PREFIX`: a GIF-magic file of exactly 8 KiB still
    /// reaches `sniff_bytes` with an 8192-byte prefix, and the answer for that
    /// state inverted in this change.
    #[test]
    fn a_truncated_gif_is_called_an_image_and_that_is_the_trade() {
        /// A real-shaped commented GIF, then cut.
        fn commented_gif(total: usize) -> Vec<u8> {
            let mut g: Vec<u8> = b"GIF89a".to_vec();
            g.extend_from_slice(&1920u16.to_le_bytes());
            g.extend_from_slice(&1080u16.to_le_bytes());
            g.push(0x80);
            g.push(0);
            g.push(0);
            g.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]);
            g.extend_from_slice(&[0x21, 0xfe]);
            while g.len() < total {
                g.push(255);
                g.extend(std::iter::repeat_n(b'D', 255));
            }
            g.truncate(total);
            g
        }

        let p = Path::new("cut.gif");
        for cut in [8192usize, 300_000, 700_000, GIF_PREFIX - 1] {
            let sn = sniff_bytes(&commented_gif(cut), p, p, false).unwrap();
            assert_eq!(
                sn.family,
                Family::Binary,
                "a GIF cut to {cut} B must still read as an image: the chain ran \
                 past EOF, which a complete GIF cannot do, and the canvas then \
                 settles it. This asserted TxtProse for three commits \
                 (0e5d740, d778f70, cf60b65), which sent 11 of 13 truncated \
                 corpus images to the prose extractor"
            );
        }
    }

    /// The canvas path's cost, which has NO size floor.
    ///
    /// Without this test nothing pins that path at all: the two budget tests
    /// below put `\n` at offset 7, which `canvas_dimension_text_cannot_write`
    /// excludes, so the canvas rule never fires for them. That is an accident
    /// of those fixtures, not a property of the rule.
    ///
    /// Both slots are exercised. The rule is `prefix[7] || prefix[9]`, and a
    /// test varying only one would let a future edit drop the other half
    /// without failing anything.
    #[test]
    fn the_canvas_path_junks_prose_at_any_size_and_the_budget_does_not_bound_it() {
        let p = Path::new("notes.txt");
        // `slot` is 7 or 9 — the two canvas high bytes the rule reads. Varying
        // only one would let a future edit drop the other half of the
        // disjunction without failing anything.
        let build = |slot: usize, high: u8, size: usize| {
            let mut v: Vec<u8> = b"GIF89axyyzest".to_vec();
            v[slot] = high;
            v.push(b'!');
            v.push(0xfe);
            v.push(b'L');
            while v.len() < size {
                v.extend_from_slice("Le format GIF reste partout sur le web. ".as_bytes());
            }
            v.truncate(size);
            v
        };
        for size in [3_000usize, 20_000, 600_000] {
            for slot in [7usize, 9] {
                for high in [0x0bu8, 0x0c, 0x1b] {
                    assert_eq!(
                        sniff_bytes(&build(slot, high, size), p, p, false)
                            .unwrap()
                            .family,
                        Family::Binary,
                        "prose with {high:#04x} at offset {slot} must be called an \
                         image at {size} bytes: the canvas path has no size floor, \
                         so any statement of this rule's cost that says \"above \
                         the budget\" describes only the other half"
                    );
                }
                assert_eq!(
                    sniff_bytes(&build(slot, b'\n', size), p, p, false)
                        .unwrap()
                        .family,
                    Family::TxtProse,
                    "\\n at offset {slot} must stay text: it is excluded from the \
                     canvas rule, and that exclusion is the only reason the two \
                     budget tests below reach the path they claim to bound"
                );
                assert_eq!(
                    sniff_bytes(&build(slot, 0x7f, size), p, p, false)
                        .unwrap()
                        .family,
                    Family::TxtProse,
                    "0x7F must stay text at offset {slot}: the rule is \"below \
                     0x20\", not \"a control byte\", and DEL is a control byte"
                );
            }
        }
    }

    /// `GIF_PREFIX` bounds the FULL-buffer path, so pin it to a fixed byte
    /// count rather than to itself — without this, `>= 300_000` passes the
    /// suite.
    ///
    /// It is not "the whole rule". `full || canvas` has two independent paths
    /// to "image" and only this one is size-gated; the canvas path is pinned by
    /// `the_canvas_path_junks_prose_at_any_size_and_the_budget_does_not_bound_it`.
    /// This fixture reaches the budget path only because `\n` at offset 7 keeps
    /// it off the canvas path, which is an accident of the fixture — written
    /// down so the next person to widen the text cost does not read this test
    /// as a safety net it is not.
    #[test]
    fn the_budget_is_the_threshold_it_claims() {
        let mut prose: Vec<u8> = b"GIF89ax".to_vec();
        prose.push(b'\n');
        prose.extend_from_slice(b"yzest");
        prose.push(b'!');
        prose.push(0xfe);
        prose.push(b'L');
        while prose.len() < 1_100_000 {
            prose.extend_from_slice("Le format GIF reste partout sur le web. ".as_bytes());
        }
        let p = Path::new("notes.txt");

        // 600 KB is over any plausible lowered budget and under this one. If a
        // future change shrinks GIF_PREFIX below this, this file — ordinary
        // windows-1252 prose — starts being indexed as an image.
        let six_hundred_k: Vec<u8> = prose.iter().copied().take(600_000).collect();
        assert_eq!(
            sniff_bytes(&six_hundred_k, p, p, false).unwrap().family,
            Family::TxtProse,
            "600 KB of prose must not be called an image; lowering GIF_PREFIX \
             below 600 KB is what would do it"
        );
        assert_eq!(
            GIF_PREFIX,
            1 << 20,
            "the budget is the rule — changing it changes which text files are \
             called images, so change the comment and the trade with it"
        );
    }

    /// The cost of deciding a budget-exhausted chain as an image, pinned so it
    /// is a recorded trade and not a later surprise.
    ///
    /// A file that outruns `GIF_PREFIX` with its chain intact is called an
    /// image, and text reaches that state easily — it has no NUL, so the walk
    /// cannot terminate in it. The entry cost is the header alone: `GIF89a`,
    /// eight bytes forming a Logical Screen Descriptor the earlier checks
    /// accept, then `0x21 0xFE`. `0xFE` is `þ` in windows-1252 and not ASCII,
    /// which is the only part ordinary text lacks — and NOT at a fixed offset:
    /// when the packed byte at 10 has bit 7 set (any accented letter does it)
    /// the Global Colour Table shifts `block` from 13 to one of 19, 25, 37, 61,
    /// 109, 205, 397 or 781 — nine possible slots, of which 13 (no colour
    /// table) is one. An earlier version of this comment said "offset 14" flat;
    /// the correction that replaced it then dropped the no-table case, which is
    /// how the count below was wrong.
    ///
    /// So this is a measured trade against merged `main`, not a free win, and
    /// both sides are pinned here:
    ///
    ///   * `main` keeps 10 corpus text negatives and junks 18 decodable GIFs
    ///     whose canvas high bytes happen to be printable.
    ///   * this rule keeps all 18 GIFs and junks those same 10 text files — but
    ///     only above the budget. At their real sizes every build keeps them as
    ///     text; it is file LENGTH that flips them, which is exactly the blind
    ///     spot the corpus could not show.
    ///
    /// The 10 are the eight `gctflag_ext_fe_p*` (packed bit 7 set, `block` 19)
    /// plus `label_fe_thorn.txt` and `label_fe_then_printable_size.txt` (no
    /// colour table, `block` 13). An earlier version of this comment said
    /// eight, because the class was enumerated from the filenames a reviewer
    /// had supplied rather than from the code path — the same mistake this file
    /// spends fifty lines warning about, made while correcting it. Above the
    /// budget the shipped rule IS round 2's `true`, so the 10 named at that
    /// bullet and the 10 here are necessarily the same set.
    ///
    /// Chosen because the 18 are real artifacts that giflib and Pillow both
    /// decode, while the 8 are fixtures that only reach this state when
    /// inflated 117x. A sweep of 403,716 real files found 66 opening with GIF
    /// magic and none carrying the comment shape at all, so neither class has a
    /// measured natural base rate — which is the honest reason to write the
    /// trade down rather than claim the rule is safe.
    #[test]
    fn prose_past_the_budget_is_called_an_image_and_prose_under_it_is_not() {
        let mut prose: Vec<u8> = b"GIF89ax".to_vec();
        prose.push(b'\n'); // 7: the canvas high byte round 4 keyed on
        prose.extend_from_slice(b"yzest");
        prose.push(b'!'); // 13
        prose.push(0xfe); // 14: windows-1252 `þ`, the shape's real cost of entry
        prose.push(b'L'); // 15: first sub-block size
        while prose.len() < GIF_PREFIX + 4096 {
            prose.extend_from_slice(
                "Le format GIF est tres ancien et reste partout sur le web. ".as_bytes(),
            );
        }
        let p = Path::new("notes.txt");

        let under: Vec<u8> = prose.iter().copied().take(200_000).collect();
        assert_eq!(
            sniff_bytes(&under, p, p, false).unwrap().family,
            Family::TxtProse,
            "prose that ends before the budget must stay text"
        );

        let over: Vec<u8> = prose.iter().copied().take(GIF_PREFIX).collect();
        assert_eq!(
            sniff_bytes(&over, p, p, false).unwrap().family,
            Family::Binary,
            "a chain intact across the whole budget is called an image — if this \
             ever needs to change, change the budget or find evidence the chain \
             can carry, do not go back to guessing from a fixed offset"
        );

        // The concrete cost, from the corpus itself: the #379 negatives built
        // to represent this exact shape are kept only by being short. This
        // reproduces `gctflag_ext_fe_p80.txt` — packed byte 0x80, so the GCT
        // moves `block` to 19 — and asserts both sides of the length boundary.
        let mut gct: Vec<u8> = b"GIF89a".to_vec();
        gct.extend_from_slice(b"pros"); // 6..10: canvas, four printable bytes
        gct.push(0x80); // 10: packed, GCT flag set by an accented letter
        gct.extend_from_slice(b"st"); // 11, 12
        gct.extend_from_slice(&[0, 0, 0, 0xff, 0xff, 0xff]); // 13..19: the GCT
        gct.push(0x21); // 19: extension introducer, shifted by the GCT
        gct.push(0xfe); // 20: comment label
        gct.push(b' '); // 21: first sub-block size
        while gct.len() < GIF_PREFIX + 4096 {
            gct.extend_from_slice("Le format GIF reste partout sur le web. ".as_bytes());
        }
        let short: Vec<u8> = gct.iter().copied().take(8_960).collect();
        assert_eq!(
            sniff_bytes(&short, p, p, false).unwrap().family,
            Family::TxtProse,
            "at the corpus's own size this file is text on every build"
        );
        let long: Vec<u8> = gct.iter().copied().take(GIF_PREFIX).collect();
        assert_eq!(
            sniff_bytes(&long, p, p, false).unwrap().family,
            Family::Binary,
            "the same bytes past the budget are junked as an image — this is the \
             cost of the rule, and merged main does NOT pay it. Keeping this \
             assertion honest matters more than keeping it green: if a future \
             change makes it text, re-measure the 18 GIFs on the other side"
        );

        // The other two, which the first version of this test did not cover:
        // no Global Colour Table, so `block` stays at 13 and the `21 FE` pair
        // sits at 13/14 — the literal "offset 14" shape. Reproduces
        // `label_fe_thorn.txt`, and it is why the trade costs 10 files, not 8.
        let mut flat: Vec<u8> = b"GIF89a fichie".to_vec(); // 0..13, packed at 10
        assert_eq!(flat[10] & 0x80, 0, "no colour table, so block stays 13");
        flat.push(0x21); // 13
        flat.push(0xfe); // 14
        flat.push(b'L'); // 15
        while flat.len() < GIF_PREFIX + 4096 {
            flat.extend_from_slice("Le format GIF reste partout sur le web. ".as_bytes());
        }
        assert_eq!(
            sniff_bytes(&flat[..8_960], p, p, false).unwrap().family,
            Family::TxtProse,
            "at its corpus size the no-table shape is text on every build"
        );
        assert_eq!(
            sniff_bytes(&flat[..GIF_PREFIX], p, p, false)
                .unwrap()
                .family,
            Family::Binary,
            "the no-table shape pays the same cost past the budget — if this is \
             not asserted the trade gets counted from filenames again"
        );
    }

    /// The other half of the same arm: prose must not reach it. `0xFE` is not
    /// ASCII, so this needs a windows-1252 byte — which `decode()` reads back
    /// as text, exactly the path that made the label-only check unsound.
    #[test]
    fn cp1252_prose_behind_a_comment_label_is_still_text() {
        let mut prose: Vec<u8> = b"GIF89a fichie!".to_vec();
        prose.push(0xfe);
        for _ in 0..400 {
            prose.extend_from_slice(
                "Le format GIF est tres ancien et reste partout sur le web. ".as_bytes(),
            );
        }
        let p = Path::new("notes.txt");
        let sn = sniff_bytes(&prose, p, p, false).unwrap();
        assert_eq!(
            sn.family,
            Family::TxtProse,
            "prose was junked as {:?} through the comment arm (#379)",
            sn.binary_kind
        );
    }

    /// The other half of the same trade: widening the qualifiers must not
    /// hand #379 back. The GIF block introducers are `0x21`, `0x2C` and
    /// `0x3B` — `!`, `,` and `;`, all printable — so "walk to the first block
    /// and check the introducer", which is the obvious rule and the one this
    /// fix was first asked for, junks ordinary sentences that happen to put
    /// punctuation at offset 13. Each fixture below does exactly that.
    ///
    /// This is the repository's "a fix that reintroduces the very class it
    /// fixes", caught in the same file it would have been reintroduced in.

    #[test]
    fn prose_that_lands_a_block_introducer_at_the_right_offset_is_still_text() {
        for (label, opener) in [
            // offset 13 is ',' -> 0x2C, an Image Descriptor introducer
            (
                "comma",
                "GIF89a header, the six bytes at the front of every GIF file. ",
            ),
            // offset 13 is '!' -> 0x21, an Extension introducer
            (
                "bang",
                "GIF89a images! They are still everywhere on the web today. ",
            ),
            // offset 13 is ';' -> 0x3B, the Trailer
            (
                "semicolon",
                "GIF87a format; the original release, superseded two years on. ",
            ),
        ] {
            let text = opener.repeat(30);
            assert_eq!(
                text.as_bytes()[13],
                match label {
                    "comma" => 0x2c,
                    "bang" => 0x21,
                    _ => 0x3b,
                },
                "{label}: fixture no longer lands an introducer at offset 13, \
                 so it stopped testing anything — fix the sentence"
            );
            let p = Path::new("notes.txt");
            let sn = sniff_bytes(text.as_bytes(), p, p, false).unwrap();
            assert_eq!(
                sn.family,
                Family::TxtProse,
                "{label}: prose was junked as {:?} — the block introducer is \
                 printable, so it cannot be the whole qualifier (#379)",
                sn.binary_kind
            );
        }
    }

    /// Round 2 of #379. The fixtures above pass on which characters happen to
    /// land at offsets 15/17/19/21, not on a property the code guarantees — so
    /// they certified a claim the qualifier did not provide. These are the
    /// counterexamples that still reached `Family::Binary` with `Some("gif")`
    /// after round 1, each recorded from a run against the real `sniff_bytes`.
    ///
    /// Two distinct holes: the 0x2C Image-Descriptor path, where all-ASCII
    /// input always leaves `packed & 0x80` clear so the geometry bounds are
    /// satisfiable by four u16s whose high bytes are spaces; and the 0x21
    /// Extension path, where `decode()`'s windows-1252 fallback makes
    /// 0xF9/0xFE/0xFF ordinary latin-1 letters.
    #[test]
    fn round_one_counterexamples_are_text_not_gifs() {
        let ascii: [(&str, String); 5] = [
            (
                "image-descriptor/format",
                "GIF89a format,1 2 3 4 5 and the rest of this note is about the format. "
                    .repeat(30),
            ),
            (
                "image-descriptor/header",
                "GIF89a header,a b c d e f g h and more prose to pad the buffer out. ".repeat(30),
            ),
            (
                "image-descriptor/fields",
                "GIF89a fields,x y z w and still more prose to fill the prefix here. ".repeat(30),
            ),
            (
                "image-descriptor/gif87a",
                "GIF87a format,1 2 3 4 5 and the rest of this note is about the format. "
                    .repeat(30),
            ),
            (
                "image-descriptor/csv",
                "GIF89a format,1 2 3 4 5\nrow,a,b,c,d\nrow2,e,f,g,h\n".repeat(60),
            ),
        ];
        for (label, text) in &ascii {
            let p = Path::new("notes.txt");
            let sn = sniff_bytes(text.as_bytes(), p, p, false).unwrap();
            assert_ne!(
                sn.family,
                Family::Binary,
                "{label}: junked as {:?} — the LZW minimum code size byte must \
                 close the 0x2C path (#379)",
                sn.binary_kind
            );
        }

        // The 0x21 Extension hole needs a byte that is not ASCII but IS a
        // latin-1 letter, so `decode()` still reads the buffer as text.
        let mut latin1: Vec<u8> = b"GIF89a fichie!".to_vec();
        latin1.push(0xf9);
        for _ in 0..40 {
            latin1.extend_from_slice(
                "Le format est tres ancien, et il reste partout sur le web. ".as_bytes(),
            );
        }
        let p = Path::new("notes.txt");
        let sn = sniff_bytes(&latin1, p, p, false).unwrap();
        assert_ne!(
            sn.family,
            Family::Binary,
            "latin-1 extension label: junked as {:?} — 0xF9 is a windows-1252 \
             letter, so the label alone cannot qualify the 0x21 path (#379)",
            sn.binary_kind
        );
    }

    /// The invariant itself, walked over every row of `MAGIC_TABLE` rather than
    /// asserted about the two rows this issue happened to name: a signature
    /// made only of printable ASCII must REFUSE a prefix that is that signature
    /// followed by ordinary prose. A new row wired to `accept` fails here.
    ///
    /// The counter is not decoration — without it a table whose printable rows
    /// all disappeared would pass this test by iterating over nothing.
    ///
    /// SCOPE: `MAGIC_TABLE` only. Three signatures are matched earlier, as
    /// early returns in `sniff_bytes` — see
    /// `signatures_matched_before_the_table` below for what that leaves open.
    #[test]
    fn every_printable_signature_carries_a_qualifier() {
        let mut printable_rows = 0;
        for &(magic, kind, qualify) in MAGIC_TABLE {
            let printable = magic.iter().all(|b| b.is_ascii_graphic() || *b == b' ');
            if !printable {
                continue;
            }
            printable_rows += 1;
            let mut sentence = magic.to_vec();
            sentence.extend(
                " is a magic number that identifies a media file format, and this \
                 sentence is about it rather than an instance of it. "
                    .repeat(30)
                    .as_bytes(),
            );
            assert!(
                !qualify(&sentence),
                "{kind}: the printable signature {:?} accepts a prefix that is \
                 that signature followed by prose — it needs a structural \
                 qualifier (#379/#380)",
                String::from_utf8_lossy(magic)
            );
            let p = Path::new("notes.txt");
            let sn = sniff_bytes(&sentence, p, p, false).unwrap();
            assert_ne!(
                sn.family,
                Family::Binary,
                "{kind}: prose opening with {:?} was junked",
                String::from_utf8_lossy(magic)
            );
        }
        assert!(
            printable_rows >= 7,
            "expected the printable signatures (GIF8, BM, 8BPS, RIFF, OggS, \
             fLaC, ID3, Kaydara FBX Binary) to be walked; saw {printable_rows} \
             — did the table lose rows, or did this filter stop matching?"
        );
    }

    /// `%PDF-`, `SQLite format 3\0` and `PK\x03\x04` never reach `MAGIC_TABLE`
    /// — they are early returns in `sniff_bytes` — so the walk above says
    /// nothing about them. Two of the three are safe for the usual reason (a
    /// byte text cannot contain: the NUL after `3`, and `\x03\x04`), and this
    /// pins that. `%PDF-` needed its own structural qualifier (`pdf_header`,
    /// #403 — same class as #379/#380) since all five of its bytes are
    /// printable ASCII; this pins that prose opening with the bare signature
    /// now reads `TxtProse`, not `Pdf`.
    #[test]
    fn signatures_matched_before_the_table() {
        for (label, opener, want) in [
            (
                "sqlite",
                "SQLite format 3 is the string at the start of every database file. ",
                Family::TxtProse,
            ),
            (
                "zip",
                "PK is the local file header signature of the ZIP format. ",
                Family::TxtProse,
            ),
            (
                "pdf",
                "%PDF- is the five byte header every PDF file begins with. ",
                Family::TxtProse,
            ),
        ] {
            let text = opener.repeat(30);
            let p = Path::new("notes.txt");
            let sn = sniff_bytes(text.as_bytes(), p, p, false).unwrap();
            assert_eq!(
                sn.family, want,
                "{label}: prose opening with a pre-table signature classified \
                 {:?}/{:?}",
                sn.family, sn.binary_kind
            );
        }
    }

    /// The positive control `every_printable_signature_carries_a_qualifier`
    /// cannot provide for `%PDF-`, since it walks `MAGIC_TABLE` only: a real
    /// PDF header must still classify `Family::Pdf`, or `pdf_header` is not a
    /// qualifier but a second way to break the format.
    #[test]
    fn a_real_pdf_header_still_classifies_as_pdf() {
        let headers: [&[u8]; 3] = [
            b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n1 0 obj\n",
            b"%PDF-1.4\r\n1 0 obj\n",
            b"%PDF-2.0\r%comment\r",
        ];
        for header in headers {
            let p = Path::new("doc.pdf");
            let sn = sniff_bytes(header, p, p, false).unwrap();
            assert_eq!(
                sn.family,
                Family::Pdf,
                "real PDF header {header:?} classified {:?}/{:?} — pdf_header \
                 rejected a spec-conformant file",
                sn.family,
                sn.binary_kind
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(s: &str) -> Family {
        let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
        classify_text(s, &lines, false)
    }

    #[test]
    fn sniff_families() {
        assert_eq!(classify("{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n"), Family::Jsonl);
        assert_eq!(
            classify("{\n  \"a\": 1,\n  \"b\": [1,2]\n}\n"),
            Family::Json
        );
        assert_eq!(
            classify("<!DOCTYPE html>\n<html><head></head></html>"),
            Family::Html
        );
        assert_eq!(
            classify("<?xml version='1.0'?>\n<r><a>1</a></r>"),
            Family::Xml
        );
        assert_eq!(classify("a,b,c\n1,2,3\n4,5,6\n"), Family::Csv);
        assert_eq!(
            classify("CREATE TABLE `t` (\n `a` int\n);\nINSERT INTO `t` VALUES (1);\n"),
            Family::SqlDump
        );
        assert_eq!(
            classify("key: value\nother: 1\nnested:\n  a: 2\n"),
            Family::Yaml
        );
    }

    /// #1984 / #2337: a schema migration is DDL with no row data. The dump
    /// extractor emits nothing for it, and `scan_file` then junks the file.
    /// Content classification stays text (so a non-`.sql` name is not forced
    /// into the code family). A `.sql` name is indexed as code: the table is
    /// a symbol and the column text is in the body.
    #[test]
    fn schema_only_sql_migration_is_code_not_an_empty_dump() {
        let migration = "-- add users\n\
                         CREATE TABLE users (\n\
                         id INTEGER PRIMARY KEY,\n\
                         email TEXT NOT NULL,\n\
                         created_at TIMESTAMP NOT NULL\n\
                         );\n\
                         \n\
                         ALTER TABLE users ADD COLUMN name TEXT;\n\
                         \n\
                         CREATE INDEX idx_users_email ON users (email);\n";
        assert_ne!(
            classify(migration),
            Family::SqlDump,
            "DDL with no INSERT/COPY is not a dump"
        );

        // One statement per line, every line ending in `;`. That shape is a
        // consistent `;`-delimited "CSV"; it must still not be a dump.
        let one_liners = "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);\n\
                          ALTER TABLE users ADD COLUMN name TEXT;\n\
                          CREATE INDEX idx_users_email ON users (email);\n";
        assert_ne!(
            classify(one_liners),
            Family::SqlDump,
            "semicolon-terminated DDL classified {:?}",
            classify(one_liners)
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("001_users.sql");
        std::fs::write(&path, migration).unwrap();
        let sn = sniff(&path).unwrap();
        assert_eq!(sn.family, Family::Code);
        let mut recs = Vec::new();
        let stats = crate::extract::extract(&path, &sn, None, &mut |r| {
            recs.push(r);
            true
        })
        .unwrap();
        assert!(
            stats.records > 0,
            "a migration must be indexed, not skipped"
        );
        assert!(
            recs.iter().any(|r| {
                r.fields.get("language").and_then(|v| v.as_str()) == Some("sql")
                    && r.fields
                        .get("defs")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| {
                            s.contains("table users") && s.contains("index idx_users_email")
                        })
                    && r.fields
                        .get("body")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.contains("email"))
            }),
            "the column definition must be searchable as code: {recs:?}"
        );
        assert!(
            recs.iter().any(|r| {
                r.fields.get("name").and_then(|v| v.as_str()) == Some("users")
                    && r.fields.get("kind").and_then(|v| v.as_str()) == Some("table")
                    && r.fields.get("line").is_some()
            }),
            "the table is its own declaration: {recs:?}"
        );
    }

    /// #2337: a comment or a routine body that mentions `INSERT`/`COPY` is
    /// not a dump. The rule-engine file in the field report is this shape.
    #[test]
    fn sql_routine_and_comment_inserts_are_code_not_junk() {
        let rule = "-- backfill: INSERT INTO rules VALUES (1);\n\
                     CREATE TABLE rules (\n\
                     id integer primary key,\n\
                     code text not null\n\
                     );\n\
                     CREATE OR REPLACE FUNCTION apply_slope(percent numeric)\n\
                     RETURNS text LANGUAGE plpgsql AS $$\n\
                     BEGIN\n\
                       INSERT INTO audit(note) VALUES ('slope');\n\
                       RETURN 'low';\n\
                     END;\n\
                     $$;\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("30_rule_engine.sql");
        std::fs::write(&path, rule).unwrap();
        let sn = sniff(&path).unwrap();
        assert_eq!(
            sn.family,
            Family::Code,
            "routine DDL classified {:?}",
            sn.family
        );
        let mut recs = Vec::new();
        let stats = crate::extract::extract(&path, &sn, None, &mut |r| {
            recs.push(r);
            true
        })
        .unwrap();
        assert!(stats.records > 0, "a routine file must not be junked");
        let defs = recs
            .iter()
            .find_map(|r| r.fields.get("defs").and_then(|v| v.as_str()))
            .unwrap_or("");
        assert!(
            defs.contains("table rules") && defs.contains("function apply_slope"),
            "{defs}"
        );
        let body = recs
            .iter()
            .find_map(|r| r.fields.get("body").and_then(|v| v.as_str()))
            .unwrap_or("");
        assert!(
            body.contains("apply_slope") && body.contains("'low'"),
            "{body}"
        );
    }

    /// #1984: `INSERT INTO … VALUES (` keeps the dump family, including the
    /// `INSERT IGNORE` form MariaDB emits, and still yields a row.
    #[test]
    fn sql_dump_with_insert_values_stays_sqldump() {
        assert_eq!(
            classify("CREATE TABLE `t` (\n `a` int\n);\nINSERT INTO `t` VALUES (1);\n"),
            Family::SqlDump
        );
        assert_eq!(
            classify("insert ignore into t (a) values (1);\n"),
            Family::SqlDump
        );
        // An INSERT … SELECT moves rows but is not a dump of literals.
        assert_ne!(
            classify("INSERT INTO t SELECT id FROM other;\n"),
            Family::SqlDump
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.sql");
        std::fs::write(
            &path,
            "CREATE TABLE `users` (`id` int, `name` varchar(64));\n\
             INSERT INTO `users` VALUES (1,'ann');\n",
        )
        .unwrap();
        let sn = sniff(&path).unwrap();
        assert_eq!(sn.family, Family::SqlDump);
        let mut recs = Vec::new();
        let stats = crate::extract::extract(&path, &sn, None, &mut |r| {
            recs.push(r);
            true
        })
        .unwrap();
        assert_eq!(stats.records, 1, "{recs:?}");
        assert_eq!(recs[0].fields["name"], serde_json::json!("ann"));
    }

    /// #1984: Postgres `COPY … FROM stdin` keeps the dump family.
    #[test]
    fn sql_dump_with_copy_from_stdin_stays_sqldump() {
        let dump = "CREATE TABLE users (id int, name text);\n\
                    COPY users (id, name) FROM stdin;\n\
                    1\tann\n\
                    \\.\n";
        assert_eq!(classify(dump), Family::SqlDump);
        assert_eq!(classify("COPY public.users FROM STDIN;\n"), Family::SqlDump);
        // The letters have to be the keyword, not a longer identifier.
        assert_ne!(
            classify("COPYRIGHT notice; CREATE TABLE t (a int);\n"),
            Family::SqlDump
        );
    }

    /// Row data that begins past the 8 KiB sniff prefix still classifies as a
    /// dump. pg_dump writes the whole schema first; deciding from the prefix
    /// alone would index that file as text.
    #[test]
    fn sql_dump_whose_insert_starts_past_the_sniff_prefix_stays_sqldump() {
        let mut body = String::from(
            "CREATE TABLE users (\n  id INTEGER PRIMARY KEY,\n  email TEXT NOT NULL\n);\n",
        );
        while body.len() <= super::PREFIX {
            body.push_str("ALTER TABLE users ADD COLUMN c_extra INTEGER;\n");
        }
        let dir = tempfile::tempdir().unwrap();

        let schema = dir.path().join("schema.sql");
        std::fs::write(&schema, &body).unwrap();
        let schema_sn = sniff(&schema).unwrap();
        assert_eq!(
            schema_sn.family,
            Family::Code,
            "schema past the prefix classified {:?}",
            schema_sn.family
        );

        body.push_str("INSERT INTO users (id, email) VALUES (1,'ann@example.com');\n");
        let dump = dir.path().join("dump.sql");
        std::fs::write(&dump, &body).unwrap();
        assert_eq!(sniff(&dump).unwrap().family, Family::SqlDump);

        // A COPY-only file whose data statement starts past the prefix.
        let mut copy_body = String::from(
            "CREATE TABLE users (\n  id INTEGER PRIMARY KEY,\n  email TEXT NOT NULL\n);\n",
        );
        while copy_body.len() <= super::PREFIX {
            copy_body.push_str("ALTER TABLE users ADD COLUMN c_extra INTEGER;\n");
        }
        copy_body.push_str("COPY users (id, email) FROM stdin;\n1\tann\n\\.\n");
        let copy = dir.path().join("copy.sql");
        std::fs::write(&copy, copy_body).unwrap();
        assert_eq!(sniff(&copy).unwrap().family, Family::SqlDump);
    }

    /// The row-data probe is a state machine over a byte stream. A keyword
    /// split across reads (the file scan uses 64 KiB chunks) must still hit,
    /// and a longer identifier must not.
    #[test]
    fn sql_row_probe_matches_across_chunk_boundaries() {
        let positive = [
            "INSERT INTO t VALUES (1)",
            "insert ignore into t(a) values(1)",
            "COPY users (id, name) FROM stdin;",
            "COPY public.users FROM STDIN",
            "INSERT\nINTO\nt\nVALUES\n(1)",
            // #360: a README fence is backticks, not a MySQL identifier quote.
            "# doc\n\n```sql\nCREATE TABLE t (id int);\nINSERT INTO t VALUES (1);\n```\n",
        ];
        // The opener and the tuple can be far apart: a wide column list, or
        // pg_dump's schema section before the first COPY.
        let mut wide_insert = String::from("INSERT INTO t (");
        wide_insert.push_str(&"col,".repeat(80));
        wide_insert.push_str(") VALUES (1)");
        let mut wide_copy = String::from("COPY t (");
        wide_copy.push_str(&"col,".repeat(80));
        wide_copy.push_str(") FROM stdin;");
        let wide = [wide_insert, wide_copy];
        for sample in positive {
            let bytes = sample.as_bytes();
            for split in 0..=bytes.len() {
                let mut probe = SqlRowProbe::default();
                let hit =
                    probe.push(&bytes[..split]) || probe.push(&bytes[split..]) || probe.finish();
                assert!(hit, "missed {sample:?} split at {split}");
            }
        }
        for sample in &wide {
            assert!(
                sql_dump_has_rows(sample.as_bytes()),
                "wide column list must still be a dump"
            );
            let bytes = sample.as_bytes();
            let mid = bytes.len() / 2;
            let mut probe = SqlRowProbe::default();
            let hit = probe.push(&bytes[..mid]) || probe.push(&bytes[mid..]) || probe.finish();
            assert!(hit, "wide column list missed across a chunk split");
        }
        for sample in [
            "CREATE TABLE t (a int);",
            "INSERT INTO t SELECT id FROM other;",
            "COPYRIGHT notice; FROM stdin;",
            "INSERT INTO t VALUES 1;",
            "REINSERT INTO t VALUES (1);",
            "-- INSERT INTO t VALUES (1);\nCREATE TABLE t (a int);",
            "/* COPY t FROM stdin; */\nCREATE TABLE t (a int);",
            "CREATE FUNCTION f() AS $$\nBEGIN\n  INSERT INTO t VALUES (1);\nEND;\n$$;",
            "CREATE FUNCTION f() AS $body$\n  INSERT INTO t VALUES (1);\n$body$;",
            "CREATE PROCEDURE p() BEGIN INSERT INTO t VALUES (1); END;",
            "SELECT 'INSERT INTO t VALUES (1)';",
        ] {
            assert!(
                !sql_dump_has_rows(sample.as_bytes()),
                "false hit on {sample:?}"
            );
        }
        // The same INSERT after the routine is a real dump, even when the
        // opening `$` of the dollar quote is the last byte of a chunk.
        let mixed = "CREATE FUNCTION f() AS $$\n  INSERT INTO t VALUES (1);\n$$;\n\
                     INSERT INTO real_rows VALUES (2);\n";
        assert!(
            sql_dump_has_rows(mixed.as_bytes()),
            "top-level INSERT after a routine must stay a dump"
        );
        let bytes = mixed.as_bytes();
        let dollar = mixed.find('$').unwrap();
        let mut probe = SqlRowProbe::default();
        let hit =
            probe.push(&bytes[..dollar + 1]) || probe.push(&bytes[dollar + 1..]) || probe.finish();
        assert!(hit, "dollar quote split across a chunk hid a later INSERT");
    }

    /// #1142 class 1: markdown opening with an HTML fragment (Hugo front-matter
    /// comment, anchor) must NOT take the XML family — the XML extractor
    /// junk-files the not-well-formed document. This is the semconv
    /// `http-spans.md` / `database-spans.md` shape (every `*-spans.md`
    /// convention page was silently unindexed).
    #[test]
    fn markdown_with_leading_html_fragment_stays_text() {
        let hugo = "<!--- Hugo front matter used to generate the website version of this page:\n\
                    linkTitle: Spans\n--->\n\n\
                    # Semantic conventions for HTTP spans\n\n\
                    **Status**: [Stable][DocumentStatus]\n\n\
                    - one\n- two\n- three\n\n\
                    | a | b |\n|---|---|\n| 1 | 2 |\n";
        assert!(
            matches!(classify(hugo), Family::TxtProse | Family::TxtLines),
            "text, not XML: {:?}",
            classify(hugo)
        );

        let anchor = "<a name=\"sec5\"></a>\n\n\
                      ## 5 Authenticator Lifecycle Management\n\n\
                      See [the spec](spec.md) for details.\n\n\
                      - verifier action\n- claim\n- assertion\n";
        assert!(
            matches!(classify(anchor), Family::TxtProse | Family::TxtLines),
            "text, not XML: {:?}",
            classify(anchor)
        );

        let floated_div = "<div class=\"text-right\" markdown=\"1\">\n\n\
                           # Digital Identity Guidelines\n\n\
                           ![](media/div-1.png)\n\n\
                           - ed1\n- ed2\n- ed3\n";
        assert!(
            matches!(classify(floated_div), Family::TxtProse | Family::TxtLines),
            "text, not XML: {:?}",
            classify(floated_div)
        );
    }

    /// #1142 class 2: labeled prose — a short `id:`/`title:` header followed by
    /// `Statement:`/`Guidance:` paragraphs (every NIST/OSCAL control file) —
    /// scores ~0.7 on `yaml_line_ratio` but does not parse as YAML; it must
    /// stay text instead of being junk-filed by the YAML extractor.
    #[test]
    fn labeled_prose_with_yaml_shaped_header_stays_text() {
        let control = "id: SP_800_171_03.08.04\n\
                       title: Media Marking\n\
                       family: Media Protection (SP_800_171_03.08)\n\
                       class: requirement\n\n\
                       Statement:\n\
                       Mark system media that contain CUI to indicate distribution limitations, handling caveats.\n\n\
                       Guidance:\n\
                       System media include digital and non-digital media, and marking is human-readable.\n\n\
                       References:\n\
                       - MP-03\n";
        assert!(
            matches!(classify(control), Family::TxtProse | Family::TxtLines),
            "text, not YAML: {:?}",
            classify(control)
        );
    }

    /// The guards are one-sided: real XML (no ATX headings) and declared
    /// `<?xml` documents keep their families, and a mapping that actually
    /// parses keeps YAML.
    #[test]
    fn xml_and_real_yaml_survive_the_1142_guards() {
        assert_eq!(
            classify("<root>\n  <a>1</a>\n  <b>2</b>\n</root>"),
            Family::Xml
        );
        assert_eq!(
            classify("<?xml version='1.0'?>\n<r>\n  <a># not a heading</a>\n</r>"),
            Family::Xml
        );
        assert_eq!(classify("a: 1\nb: 2\nc: 3\n"), Family::Yaml);
        assert_eq!(
            classify("key: value\nother: 1\nnested:\n  a: 2\n"),
            Family::Yaml
        );
        // A pure `- item` list IS a valid YAML sequence and stays YAML.
        assert_eq!(classify("- one\n- two\n- three\n- four\n"), Family::Yaml);
    }

    #[test]
    fn markdown_signature_needs_heading_and_three_markers() {
        fn n(s: &str) -> Vec<&str> {
            s.lines().filter(|l| !l.trim().is_empty()).collect()
        }
        assert!(markdown_signature(&n("# T\n\n- a\n- b\n- c\n")));
        assert!(
            !markdown_signature(&n("- a\n- b\n- c\n- d\n")),
            "no heading"
        );
        assert!(
            !markdown_signature(&n("# T\n\n- a\n- b\n")),
            "only 2 markers"
        );
        assert!(
            !markdown_signature(&n("#NotAHeading\n\n- a\n- b\n- c\n")),
            "no space"
        );
    }

    /// `[package]`-style openers are TOML/INI table headers, not JSON
    /// arrays. Before the guard, Cargo.toml sniffed as Json, the JSON
    /// extractor junked it, and cratecite's crate table stayed empty on
    /// every real repository (its dst must be an INDEXED Cargo.toml).
    #[test]
    fn toml_table_header_is_not_json() {
        let cargo = "[package]\nname = \"xerj-fts\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                     [dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\
                     serde_json = \"1\"\nanyhow = \"1\"\n";
        assert_eq!(classify(cargo), Family::TxtLines);
        let ini = "[Unit]\nDescription=demo\nAfter=network.target\n\n\
                   [Service]\nExecStart=/bin/true\nRestart=always\n\n\
                   [Install]\nWantedBy=multi-user.target\n";
        assert_eq!(classify(ini), Family::TxtLines);
        // …while real JSON arrays keep their family.
        assert_eq!(classify("[1, 2, 3]\n"), Family::Json);
        assert_eq!(
            classify("[\n  {\"a\": 1},\n  {\"a\": 2}\n]\n"),
            Family::Json
        );
    }

    /// #1983: a README that opens with a badge or link row starts with `[`
    /// and contains `:`, so the old JSON-start test sniffed it as JSON and
    /// the extractor junked the file. The name is irrelevant — sniffing
    /// never trusts the extension — so the same shape must be prose with
    /// and without `.md`. A pretty-printed JSON array, a JSON value cut off
    /// by the sniff prefix, and a JSON string that merely *contains* a
    /// badge stay JSON.
    #[test]
    fn readme_opening_with_a_badge_or_link_row_is_prose_not_json() {
        let badge = "[![CI](https://example.com/badge.svg)](https://example.com/actions)\n\n\
                     # Widget\n\n\
                     Widget is a reference implementation of the widget protocol.\n\
                     Agents should be able to quote this sentence from the index.\n";
        let links = "[Docs](https://x) | [Discord](https://y)\n\n\
                     # Widget\n\n\
                     Widget is a reference implementation of the widget protocol.\n\
                     Agents should be able to quote this sentence from the index.\n";
        // `{` opener that is a note, not an object. Same failure mode.
        let brace = "{this is a note, not a JSON object\n\n\
                     # Widget\n\n\
                     The opening brace is prose punctuation, not a document.\n";
        // Same badge text under both names: the extension is not what decides.
        for (name, text) in [
            ("README.md", badge),
            ("README", badge),
            ("LINKS", links),
            ("NOTE", brace),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let sn = sniff(&path).unwrap();
            assert!(
                matches!(sn.family, Family::TxtProse | Family::TxtLines),
                "{name} classified as {:?}, want prose",
                sn.family
            );
            let mut recs = Vec::new();
            let stats = crate::extract::extract(&path, &sn, None, &mut |r| {
                recs.push(r);
                true
            })
            .unwrap();
            assert_eq!(stats.junk, 0, "{name} was junked");
            assert!(!recs.is_empty(), "{name} produced no records");
            let indexed = recs
                .iter()
                .filter_map(|r| {
                    r.fields
                        .get("body")
                        .or_else(|| r.fields.get("text"))
                        .and_then(|v| v.as_str())
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                indexed.contains("Widget"),
                "{name} records lost the document text: {indexed}"
            );
        }

        let pretty =
            "[\n  {\"id\": 1, \"name\": \"alpha\"},\n  {\"id\": 2, \"name\": \"beta\"}\n]\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("array.txt");
        std::fs::write(&path, pretty).unwrap();
        let sn = sniff(&path).unwrap();
        assert_eq!(sn.family, Family::Json, "pretty-printed JSON array");
        let mut n = 0usize;
        let stats = crate::extract::extract(&path, &sn, None, &mut |_r| {
            n += 1;
            true
        })
        .unwrap();
        assert_eq!(stats.junk, 0);
        assert_eq!(n, 2, "one record per array element");

        // A badge stored *inside* a JSON string is still a JSON array.
        assert_eq!(
            classify(
                "[\n  \"[![CI](https://example.com/badge.svg)](https://example.com/actions)\"\n]\n"
            ),
            Family::Json
        );
        // Sniff prefix cut mid-value (the long-first-line JSONL shape).
        assert_eq!(
            classify("{\"id\":1,\"name\":\"alpha\",\"bio\":\"this value is cut off mid-string"),
            Family::Json
        );
        // Under the JSONL line-ratio, but the file still opens with a JSON
        // value, so it stays Json and the extractor's line fallback runs.
        assert_eq!(
            classify("{\"a\":1}\n{\"a\":2}\nnot json\nnot json\nnot json\n"),
            Family::Json
        );
        // Link text that is itself a JSON value (`true`, `1`) is still a link.
        assert!(
            matches!(
                classify("[true](https://example.com)\n\n# Widget\n\nA link, not an array.\n"),
                Family::TxtProse | Family::TxtLines
            ),
            "keyword link text"
        );
        assert!(
            matches!(
                classify("[1](https://example.com)\n\n# Widget\n\nA link, not an array.\n"),
                Family::TxtProse | Family::TxtLines
            ),
            "numeric link text"
        );
    }

    #[test]
    fn csv_dialect_semicolon_decimal_comma() {
        let lines = vec![
            "geraet;zeitpunkt;temperatur_c",
            "dev-1;2026-03-09T02:09:26Z;50,6",
            "dev-2;2026-03-10T19:10:36Z;57,0",
        ];
        let d = sniff_csv_dialect(&lines).unwrap();
        assert_eq!(d.delim, b';');
        assert!(d.has_header);
        assert!(d.decimal_comma);
    }
}

#[cfg(test)]
mod text_family_tests {
    use super::*;

    fn kind(text: &str) -> Family {
        let nonblank: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        txt_kind(&nonblank)
    }

    /// Full text classifier — access logs and syslog are claimed by the `Logs`
    /// family before `txt_kind` is ever consulted, so they must be asserted
    /// through the real entry point rather than against `txt_kind` directly.
    fn classify_full(text: &str) -> Family {
        let nonblank: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        classify_text(text, &nonblank, false)
    }

    /// Same, as a file whose name says markdown (#2447).
    fn classify_full_named(text: &str, md_named: bool) -> Family {
        let nonblank: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        classify_text(text, &nonblank, md_named)
    }

    /// #2447: a short markdown file with YAML frontmatter was still sniffed as
    /// YAML, so the YAML extractor kept the frontmatter mapping and dropped the
    /// body — a docs corpus that is mostly short pages indexed nothing searchable.
    ///
    /// The line tier cannot decide this on its own: `- item` bullets and
    /// `Key: value` prose are valid YAML. All four shapes below were `Yaml`
    /// before this change, and a frontmatter-less twin of each was prose. The
    /// name is what settles it, exactly as the code branch settles "code vs
    /// prose" by extension.
    #[test]
    fn short_markdown_with_frontmatter_is_not_yaml() {
        let bodies = [
            "- npm\n- pnpm\n- yarn\n",
            "- [Install](install.md)\n- [Usage](usage.md)\n",
            "Note: read this first\nWarning: mind the gap\n",
            "# Steps\n\n- one\n- two\n",
        ];
        for body in bodies {
            let with_frontmatter = format!("---\ntitle: A page\ntags: [a, b]\n---\n\n{body}");
            // The content-only decision is the bug, stated here so the test
            // carries its own before/after: bullets and `Key: value` prose are
            // valid YAML, so nothing in the text says markdown.
            assert_eq!(
                classify_full_named(&with_frontmatter, false),
                Family::Yaml,
                "content alone reads this as YAML, body was {body:?}"
            );
            assert_eq!(
                classify_full_named(&with_frontmatter, true),
                Family::TxtProse,
                "a .md file with frontmatter must index its body, body was {body:?}"
            );
        }
    }

    /// The markdown name must not swallow a genuinely structured body: the
    /// frontmatter-over-CSV case from #587 item 1 still resolves by the body.
    #[test]
    fn a_markdown_name_does_not_override_a_structured_body() {
        let csv = "---\ntitle: Team roster\n---\n\nname,role\nalice,eng\nbob,design\n";
        assert_eq!(classify_full_named(csv, true), Family::Csv);
    }

    /// A name that does not say markdown keeps the old content-only decision, so
    /// a real YAML stream under `---` is still YAML.
    #[test]
    fn a_yaml_stream_keeps_yaml_when_the_name_does_not_say_markdown() {
        let stream = "---\napiVersion: v1\nkind: List\n---\napiVersion: v1\nkind: Pod\n";
        assert_eq!(classify_full_named(stream, false), Family::Yaml);
    }

    /// #1504: `journalctl -o short-iso` output and vsftpd `xferlog` transfer
    /// records are line-oriented logs. Both used to fall through to
    /// `TxtProse`: the field report's syslog and transfer files were shredded
    /// into prose chunks with no timestamp/host/program fields to filter on.
    /// Asserted through the full classifier — `classify_text` claims the
    /// `Logs` family before `txt_kind` is consulted.
    #[test]
    fn iso_syslog_and_xferlog_files_classify_as_logs() {
        let iso = "2026-10-16T09:06:58+0200 pbx systemd[1]: Started vsftpd service\n\
                   2026-10-16T09:06:59+0200 pbx vsftpd[1234]: CONNECT: Client \"10.0.0.7\"\n\
                   2026-10-16T09:07:01+0200 pbx sshd[1235]: Accepted publickey for admin\n\
                   2026-10-16T09:07:02+0200 pbx (ogon-ops)[2357880]: Unable to locate executable\n";
        assert_eq!(classify_full(iso), Family::Logs);

        let xfer = "Fri Oct 16 09:06:58 2026 1 10.0.0.7 4242 /uploads/fw.bin b _ o r admin ftp 0 * c\n\
                    Fri Oct 16 09:07:10 2026 2 10.0.0.7 10 /uploads/invalid.bin b _ o r admin ftp 0 * i\n\
                    Sat Oct 17 11:00:00 2026 0 10.0.0.9 0 /pub/README b _ i a guest ftp 0 * c\n";
        assert_eq!(classify_full(xfer), Family::Logs);

        // The RFC3164 control keeps classifying (no regression).
        let rfc = "Oct 16 09:06:58 pbx vsftpd[1234]: CONNECT: Client \"10.0.0.7\"\n\
                   Oct 16 09:07:01 pbx sshd[1235]: Accepted publickey for admin\n\
                   Oct 16 09:07:02 pbx pbx-phone[990]: SIP engine not registered\n";
        assert_eq!(classify_full(rfc), Family::Logs);

        // Desk-phone syslog carries a `<PRI>` and often a space before the
        // pid bracket. RFC 5424 puts a version digit between `<PRI>` and an
        // ISO timestamp. Both used to miss every template and land in
        // `TxtProse`, so timestamp, host and severity were not fields.
        let phone = "<131>Oct 16 09:06:58 192.168.1.20 SIP [990]: registration failed\n\
                     <134>Oct 16 09:07:01 192.168.1.20 SIP [990]: call cleared\n\
                     <131>Oct 16 09:07:02 192.168.1.21 SIP[991]: SIP engine not registered\n";
        assert_eq!(classify_full(phone), Family::Logs);

        let rfc5424 = "<134>1 2026-10-16T09:06:58.123Z 10.0.0.50 sipd 4321 - - SIP engine not registered\n\
                       <131>1 2026-10-16T09:07:01.000Z 10.0.0.50 sipd 4321 - - registration failed\n\
                       <165>1 2003-10-11T22:14:15.003Z mymachine.example.com evntslog - ID47 [exampleSDID@32473 iut=\"3\"] An application event log entry\n";
        assert_eq!(classify_full(rfc5424), Family::Logs);
    }

    /// #1504 review: the ISO-syslog template must not steal files from Csv or
    /// TxtProse. Each shape below matched a looser draft of the template
    /// (`\s+` separators, any `word:` tag) and changed family; they are CSV
    /// or prose, never logs. The chosen rule is stated in the `isosyslog`
    /// template comment: single spaces, a tag starting with a letter or `(`,
    /// and either a numeric `[pid]` bracket or a bare `kernel`/`sudo`/`su`/
    /// `audit`/`(unit)` tag.
    #[test]
    fn iso_stamped_non_syslog_files_do_not_classify_as_logs() {
        let tsv = "2026-10-16T09:06:58Z\tGET\thttps://example.com/a\t200\n\
                   2026-10-16T09:06:59Z\tPOST\thttps://example.com/b\t201\n\
                   2026-10-16T09:07:00Z\tGET\thttps://example.com/c\t404\n";
        assert_ne!(classify_full(tsv), Family::Logs, "TSV is Csv, not Logs");

        let zap = "2026-10-16T09:06:58.123+0200\tINFO\tapp/main.go:42\tstarted\n\
                   2026-10-16T09:06:59.456+0200\tWARN\tapp/db.go:17\tslow query\n\
                   2026-10-16T09:07:00.789+0200\tERROR\tapp/api.go:88\tpanic\n";
        assert_ne!(
            classify_full(zap),
            Family::Logs,
            "zap dev log is Csv, not Logs"
        );

        let elb = "2015-05-13T23:39:43.945958Z my-lb 192.168.131.39:2817 10.0.0.1:80 0.000022 0.086224 0.000021 200 200 0 57 \"GET http://www.example.com:80/ HTTP/1.1\" \"curl/7.38.0\" - -\n\
                   2015-05-13T23:39:44.945958Z my-lb 192.168.131.39:2817 10.0.0.1:80 0.000022 0.086224 0.000021 200 200 0 57 \"GET http://www.example.com:80/ HTTP/1.1\" \"curl/7.38.0\" - -\n\
                   2015-05-13T23:39:45.945958Z my-lb 192.168.131.39:2817 10.0.0.1:80 0.000022 0.086224 0.000021 200 200 0 57 \"GET http://www.example.com:80/ HTTP/1.1\" \"curl/7.38.0\" - -\n";
        assert_ne!(
            classify_full(elb),
            Family::Logs,
            "ELB access log is prose, not Logs"
        );

        let git = "2026-10-16T09:06:58+02:00 a1b2c3d feat: add x\n\
             2026-10-16T09:06:59+02:00 b2c3d4e fix: correct y\n\
             2026-10-16T09:07:00+02:00 c3d4e5f docs: describe z\n";
        assert_ne!(
            classify_full(git),
            Family::Logs,
            "git log is prose, not Logs"
        );

        let notes = "2026-10-16T09:06:58 retro notes: we shipped rc.96\n\
                     2026-10-16T09:07:00 retro notes: the bench held\n\
                     2026-10-16T09:07:05 retro notes: next is review\n";
        assert_ne!(
            classify_full(notes),
            Family::Logs,
            "timestamped notes are prose, not Logs"
        );

        // A `<PRI>` prefix is not enough. Without the timestamp shape these
        // stay prose — the new phone/RFC5424 templates must not claim them.
        let pri_prose = "<134> this is not a timestamp host prog: msg\n\
                         <131> notes from the retro about the release\n\
                         <999> hello the configuration is invalid\n";
        assert_ne!(
            classify_full(pri_prose),
            Family::Logs,
            "a priority-looking prefix without a timestamp is prose"
        );
    }

    /// Regression: a markdown document with `## Headings` averages ~50 chars
    /// over 7 lines, which the length-only rule classified as TxtLines — the
    /// same corpus's 5-line runbook (avg 59) went to TxtProse. Same content
    /// type, two families, two field names, incomparable BM25 statistics.
    #[test]
    fn markdown_with_headings_is_prose() {
        let md = "# Postmortem: checkout outage, 14 June 2026\n\n\
                  ## Impact\n\
                  Checkout was unavailable for 51 minutes.\n\n\
                  ## Root cause\n\
                  The payment gateway TLS certificate expired.\n\n\
                  ## Resolution\n\
                  We reloaded the service and added an alert.\n";
        assert_eq!(kind(md), Family::TxtProse);
    }

    #[test]
    fn short_runbook_is_still_prose() {
        let md = "# Database runbook\n\n\
                  ## Failover\n\
                  Promote the standby with pg_ctl promote.\n\n\
                  ## Pool exhaustion\n\
                  Symptoms are rising p99 and pool errors in the logs.\n";
        assert_eq!(kind(md), Family::TxtProse);
    }

    /// #551: a markdown/prose file that opens with a `---` frontmatter block was
    /// sniffed as YAML — the YAML extractor keeps the frontmatter mapping and the
    /// first paragraph and discards the body (silent data loss on the dominant
    /// markdown convention: Jekyll/Hugo/Obsidian/Docusaurus/MkDocs/Astro, and
    /// Claude Code skill files). With the closing-`---` lookahead the file is
    /// classified by its body — identically to a frontmatter-less twin — so the
    /// whole document is indexed.
    #[test]
    fn markdown_frontmatter_is_classified_by_its_body_not_yaml() {
        let with_frontmatter = "---\n\
                                title: Widget outage\n\
                                date: 2026-01-15\n\
                                tags: [widget, outage]\n\
                                ---\n\n\
                                # Outage postmortem\n\n\
                                The sprocket pool was exhausted.\n\n\
                                ## Resolution\n\
                                Raised the sprocket pool size from 4 to 16.\n";
        // Byte-identical body, no frontmatter.
        let no_frontmatter = "# Outage postmortem\n\n\
                              The sprocket pool was exhausted.\n\n\
                              ## Resolution\n\
                              Raised the sprocket pool size from 4 to 16.\n";
        let twin = classify_full(no_frontmatter);
        assert_ne!(
            twin,
            Family::Yaml,
            "sanity: the body itself is prose, not YAML"
        );
        assert_eq!(
            classify_full(with_frontmatter),
            twin,
            "markdown frontmatter must be classified by its body, identical to the \
             frontmatter-less twin, not routed to the YAML extractor (#551)"
        );
    }

    /// #587 (item 1): the #551 frontmatter lookahead classified the body with
    /// `txt_kind` only, so a frontmatter-over-CSV/JSON body was mislabelled a
    /// prose family while its frontmatter-less twin was `Csv`/`Jsonl`. Running
    /// the body through the structured branches makes the family match the twin
    /// for a structured body (a prose body still classifies as prose — the #551
    /// test above).
    #[test]
    fn frontmatter_over_a_structured_body_is_classified_by_that_body() {
        // CSV body under YAML frontmatter.
        let csv_body = "name,role,team\n\
                        alice,eng,core\n\
                        bob,design,platform\n\
                        carol,pm,growth\n";
        let csv_with_frontmatter =
            format!("---\ntitle: Team roster\nowner: ops\n---\n\n{csv_body}");
        let csv_twin = classify_full(csv_body);
        assert_eq!(csv_twin, Family::Csv, "sanity: the bare body is CSV");
        assert_eq!(
            classify_full(&csv_with_frontmatter),
            csv_twin,
            "a frontmatter-over-CSV body must be classified by its structured family \
             (CSV), identical to the frontmatter-less twin (#587)"
        );

        // JSONL body under YAML frontmatter.
        let json_body = "{\"id\":1,\"name\":\"a\"}\n{\"id\":2,\"name\":\"b\"}\n";
        let json_with_frontmatter = format!("---\nsource: export\ncount: 2\n---\n\n{json_body}");
        let json_twin = classify_full(json_body);
        assert_eq!(json_twin, Family::Jsonl, "sanity: the bare body is JSONL");
        assert_eq!(
            classify_full(&json_with_frontmatter),
            json_twin,
            "a frontmatter-over-JSON body must be classified by its structured family \
             (JSONL), identical to the frontmatter-less twin (#587)"
        );
    }

    /// #551 guardrail: the frontmatter lookahead must not reclassify real YAML.
    /// A single document (leading `---` marker, no prose body) and a
    /// multi-document stream (the body after the first `---` separator is itself
    /// YAML) both stay `Yaml`.
    #[test]
    fn yaml_documents_are_unaffected_by_the_frontmatter_lookahead() {
        let pure = "---\n\
                    name: widget-service\n\
                    replicas: 3\n\
                    ports:\n\
                    \x20 - 8080\n\
                    \x20 - 9090\n\
                    env:\n\
                    \x20 LOG_LEVEL: info\n";
        assert_eq!(classify_full(pure), Family::Yaml);

        let multi = "---\n\
                     name: first\n\
                     value: 1\n\
                     ---\n\
                     name: second\n\
                     value: 2\n\
                     kind: config\n";
        assert_eq!(classify_full(multi), Family::Yaml);
    }

    /// #587 (item 2): the lookahead's only test for "is this body YAML?" was
    /// the *line shape* of the body — majority `key:` / `- item`. A genuine
    /// multi-document YAML stream whose second document is dominated by a
    /// block scalar, comments and continuation lines fails that test (those
    /// lines are not `key:`-shaped), so the whole stream was re-classified as
    /// prose and lost its per-document key structure. `parses_as_yaml_stream`
    /// separates the two: this body parses as a YAML mapping, whereas a
    /// markdown body halts `serde_yaml`'s iterator.
    #[test]
    fn multi_document_yaml_with_a_prose_heavy_document_stays_yaml() {
        let multi = "---\n\
                     name: release-notes\n\
                     version: 2.4.0\n\
                     ---\n\
                     # notes for the operators\n\
                     summary: |\n\
                     \x20 The sprocket pool was exhausted during the Tuesday deploy.\n\
                     \x20 Raising the pool size from 4 to 16 restored throughput.\n\
                     \x20 Watch the queue depth dashboard for the next 24 hours.\n\
                     \x20 A follow-up ticket tracks the autoscaler change.\n";
        // Guard the premise: the body really is majority non-`key:`-shaped, so
        // the line-shape tier alone routes it away from YAML.
        let body: Vec<&str> = multi
            .lines()
            .filter(|l| !l.trim().is_empty())
            .skip(4)
            .collect();
        assert!(
            yaml_like_count(&body) * 2 < body.len(),
            "premise: the prose-heavy document is not majority YAML-shaped"
        );
        assert_eq!(
            classify_full(multi),
            Family::Yaml,
            "a multi-document YAML stream whose later document is prose-heavy must \
             stay YAML — it parses as a YAML stream, unlike a markdown body (#587)"
        );
    }

    /// The alias-bomb shape from #3157: 9 anchors, `a0` a flow sequence of
    /// 1000 plain scalars, each later anchor 100 references to the previous
    /// one, 12 comment lines so the frontmatter gate passes. 7,351 bytes,
    /// expanding to 17.85 GiB RSS through the unguarded `Value` parse.
    fn yaml_alias_bomb() -> String {
        let mut s = String::from("---\nt: t\n---\n");
        for _ in 0..12 {
            s.push_str("# c\n");
        }
        s.push_str("a0: &a0 [");
        s.push_str(&vec!["lol"; 1000].join(","));
        s.push_str("]\n");
        for i in 1..=8usize {
            s.push_str(&format!("a{i}: &a{i} ["));
            s.push_str(&vec![format!("*a{}", i - 1); 100].join(","));
            s.push_str("]\n");
        }
        s
    }

    /// #3157: an alias bomb must not be called YAML, and must not be
    /// materialised. Before the node-budget gate this test OOM-killed the
    /// runner (7,351 bytes expanding to 17.85 GiB RSS).
    #[test]
    fn yaml_alias_bomb_is_not_yaml() {
        let bomb = yaml_alias_bomb();
        assert_eq!(
            bomb.len(),
            7351,
            "fixture must match the reported repro size"
        );
        assert!(
            !parses_as_yaml_stream(&bomb),
            "an alias bomb must fail the parse tier, not expand into a Value (#3157)"
        );
        assert_ne!(
            classify_full(&bomb),
            Family::Yaml,
            "an alias bomb must fail closed to text, never reach the YAML extractor (#3157)"
        );
    }

    /// #587 (item 3): the lookahead required `body.len() >= 2`, so a
    /// frontmatter file whose body is a single non-blank line still went to
    /// the YAML extractor, which keeps the frontmatter mapping and discards
    /// that line — the #551 loss, on the smallest possible file.
    #[test]
    fn frontmatter_over_a_single_prose_line_is_classified_by_that_line() {
        let note = "---\n\
                    title: Standup note\n\
                    date: 2026-02-03\n\
                    ---\n\n\
                    Deploy is blocked on the sprocket pool change.\n";
        assert_eq!(
            classify_full(note),
            Family::TxtProse,
            "a one-line prose body under frontmatter must be classified by that \
             line, not handed to the YAML extractor that drops it (#587)"
        );

        // The other side of the same boundary: a one-line *YAML* body after a
        // document separator is still YAML.
        let yaml = "---\n\
                    name: first\n\
                    ---\n\
                    name: second\n";
        assert_eq!(classify_full(yaml), Family::Yaml);
    }

    /// Guardrail for the parse tier added in #587 item 2: it must not drag
    /// ordinary markdown bodies back into YAML. Each of these is a real
    /// markdown shape whose body is majority non-`key:`-shaped, so each one
    /// reaches the parse; each must still come out prose.
    #[test]
    fn markdown_bodies_are_not_rescued_into_yaml_by_the_parse_tier() {
        let bodies = [
            // Task list — `- [ ] x` is invalid YAML (flow sequence then scalar).
            "- [ ] drain the pool\n- [x] raise the limit\n- [ ] verify p99\n",
            // Fenced code block.
            "# How to\nRun this:\n```sh\nxerj autoindex .\n```\nThen read the catalog.\n",
            // Table.
            "| stage | owner |\n|---|---|\n| build | core |\n| ship | ops |\n",
            // Headings and paragraphs.
            "# Title\n## Section one\nSome text about the thing.\n## Section two\nMore text.\n",
            // Emphasis opener — `*` is the YAML alias indicator.
            "**Note**: the pool is small.\nRaise it before the next deploy.\n",
        ];
        for body in bodies {
            let with_frontmatter = format!("---\ntitle: Note\nowner: ops\n---\n\n{body}");
            assert_ne!(
                classify_full(&with_frontmatter),
                Family::Yaml,
                "markdown body must not be classified YAML by the parse tier: {body:?}"
            );
        }
    }

    /// The record-stream side must be unaffected — these are what TxtLines is for.
    #[test]
    fn access_logs_stay_line_records() {
        let log = (0..20)
            .map(|i| format!(
                "10.0.0.{i} - - [01/Jun/2026:10:00:00 +0000] \"GET /api/checkout HTTP/1.1\" 200 {i}00 \"-\" \"Mozilla/5.0\""
            ))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(classify_full(&log), Family::Logs);
    }

    #[test]
    fn syslog_stays_line_records() {
        // One message in five ends with a period — well under the threshold.
        let msgs = [
            "sshd[123]: Accepted publickey for deploy from 10.0.3.4 port 55212",
            "kernel: Out of memory: Killed process 8123 (java)",
            "cron[99]: session opened for user root by (uid=0)",
            "postfix[7]: connection timed out while talking to upstream",
            "systemd[1]: Started Daily apt download activities.",
        ];
        let log = (0..6)
            .flat_map(|_| msgs.iter().map(|m| format!("Jun  1 10:00:00 host1 {m}")))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(classify_full(&log), Family::Logs);
    }

    #[test]
    fn source_code_stays_line_records() {
        let code = "pub struct Pool { max: usize, in_use: usize }\n\
                    impl Pool {\n\
                    pub fn acquire(&mut self) -> Result<Conn, PoolError> {\n\
                    if self.in_use >= self.max { return Err(PoolError::Exhausted); }\n\
                    self.in_use += 1;\n\
                    Ok(Conn::new())\n\
                    }\n\
                    }\n\
                    fn helper() -> u32 { 42 }\n\
                    const LIMIT: usize = 10;\n";
        assert_eq!(kind(code), Family::TxtLines);
    }

    #[test]
    fn long_lines_are_prose_regardless_of_punctuation() {
        let t = (0..10)
            .map(|_| "x".repeat(120))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(kind(&t), Family::TxtProse);
    }

    /// Regression: a markdown checklist (`- [ ]` task items under a heading)
    /// used to sniff as YAML — 2 of 3 nonblank lines start with `- ` — and
    /// the YAML extractor then junk-filed it (and, before the yaml_x
    /// non-progress fix, hung on it). Checkbox items are invalid YAML and
    /// must not count as YAML evidence.
    #[test]
    fn markdown_checklist_is_prose_not_yaml() {
        let md = "# Launch checklist\n\n\
                  - [ ] Sign off the [business plan](01-business-plan.md)\n\
                  - [x] Close out permits\n\
                  - [ ] Dry run: two full batches back to back\n";
        assert_eq!(classify_full(md), Family::TxtProse);
        // A real YAML list is still YAML.
        let yaml = "- alpha\n- beta\n- gamma\n";
        assert_eq!(classify_full(yaml), Family::Yaml);
    }

    /// Regression (second-brain demo vault, live 2026-07-30): a markdown
    /// note hard-wrapped at ~75 columns averages < 60 chars/line and ends
    /// most lines mid-sentence, so it scored below the 0.40 sentence ratio
    /// and landed in TxtLines — silently losing its title, its `s0` section
    /// anchor, and its wikilink detection (8 of 39 vault files). A file that
    /// opens with an ATX heading and shows markdown link syntax (or some
    /// terminal punctuation) is markdown prose.
    #[test]
    fn hard_wrapped_markdown_note_is_prose_not_lines() {
        let md = "# Hydration\n\n\
                  Hydration is water as a percentage of flour weight, the core of\n\
                  [[baker-percentages]]. 65% is a tight sandwich loaf; 75-80% is where open\n\
                  [[crumb-structure]] lives; past 85% the dough demands real skill.\n\n\
                  Higher hydration = looser dough, longer bulk, bigger holes. It is the single\n\
                  most consequential number in the formula.\n";
        assert_eq!(classify_full(md), Family::TxtProse);
        // No heading opener → the rescue must not fire: a Python file whose
        // comment banner starts mid-file stays wherever the base heuristics
        // put it, and a shebang is not a heading.
        let sh = "#!/usr/bin/env bash\n\
                  set -euo pipefail\n\
                  for f in a b c; do\n\
                  echo one\n\
                  echo two\n\
                  echo three\n\
                  done\n";
        assert_eq!(classify_full(sh), Family::TxtLines);
    }
}

#[cfg(test)]
mod mail_and_archive_sniff_tests {
    use super::*;
    use std::path::Path;

    fn sniffed(bytes: &[u8], name: &str, gzip: bool) -> Sniffed {
        sniff_bytes(bytes, Path::new(name), Path::new(name), gzip).unwrap()
    }

    fn family(text: &str, name: &str) -> Family {
        sniffed(text.as_bytes(), name, false).family
    }

    const SEP: &str = "From 1787654321098765432@xxx Tue Nov 14 22:13:20 +0000 2023";
    const HEADERS: &str = "From: Dana Klein <dana@example.org>\nTo: alex@example.org\n\
                           Subject: Term sheet\nDate: Tue, 14 Nov 2023 22:13:20 +0000\n\
                           Message-ID: <a@example.org>\n\nbody text\n";

    /// A mailbox is recognised by what is IN it. Thunderbird folders have no
    /// extension, Apple Mail's file is literally `mbox`, and Takeout's has
    /// spaces in its name — none of which may matter.
    #[test]
    fn a_mailbox_is_detected_by_content_under_any_name() {
        let lf = format!("{SEP}\n{HEADERS}");
        let crlf = lf.replace('\n', "\r\n");
        for name in [
            "Inbox",
            "mbox",
            "All mail Including Spam and Trash.mbox",
            "export.txt",
            "x.eml",
        ] {
            assert_eq!(family(&lf, name), Family::Mbox, "LF {name}");
            assert_eq!(family(&crlf, name), Family::Mbox, "CRLF {name}");
        }
        // Blank lines before the first separator are tolerated.
        assert_eq!(family(&format!("\n\n{lf}"), "Inbox"), Family::Mbox);
        // So is a UTF-8 byte-order mark (review finding on PR #949: such a
        // file was junked as a "yaml candidate" and none of its mail indexed).
        assert_eq!(family(&format!("\u{feff}{lf}"), "bom.mbox"), Family::Mbox);
        assert_eq!(family(&format!("\u{feff}{crlf}"), "bom.mbox"), Family::Mbox);
        // Thunderbird and mutt separators.
        for sep in [
            "From - Tue Oct 10 12:34:56 2023",
            "From MAILER-DAEMON Fri Jul  8 12:08:34 2011",
        ] {
            assert_eq!(
                family(&format!("{sep}\n{HEADERS}"), "Sent"),
                Family::Mbox,
                "{sep}"
            );
        }
    }

    /// …and the extension alone proves nothing.
    #[test]
    fn the_mbox_extension_is_not_evidence() {
        let prose = "Notes about the mbox format.\n\nIt is older than MIME and it shows.\n";
        assert_ne!(family(prose, "notes.mbox"), Family::Mbox);
        // Prose that opens with the word "From" and even looks a bit like mail.
        let essay = format!("From what I understand, the deal closes Monday.\n{HEADERS}");
        assert_ne!(family(&essay, "essay.mbox"), Family::Mbox);
        // A real separator followed by something that is not a message.
        let log = format!("{SEP}\nname: app\nversion: 2\nport: 8080\n");
        assert_ne!(family(&log, "weird.mbox"), Family::Mbox);
        // A QUOTED separator is body text of some other file, not a mailbox.
        assert_ne!(
            family(&format!(">{SEP}\n{HEADERS}"), "reply.mbox"),
            Family::Mbox
        );
        // A single message with no separator stays an email.
        assert_eq!(family(HEADERS, "one.mbox"), Family::Eml);
    }

    /// The sniffer only ever sees a PREFIX of the file, cut at a byte count, so
    /// the cut lands inside multi-byte characters as a matter of course. Every
    /// prefix length of a mailbox full of them: no panic (panic = abort), and
    /// once the headers are in view the answer is stable.
    #[test]
    fn a_prefix_cut_inside_a_multibyte_character_never_panics() {
        let mbox = format!(
            "{SEP}\nFrom: 山田 太郎 <yamada@example.org>\nTo: محمد علي <ali@example.org>\n\
             Subject: 設計書 — Überweisung\nDate: Tue, 14 Nov 2023 22:13:20 +0000\n\
             Message-ID: <a@example.org>\n\nمرحبا بالعالم 設計書 Grüße\n"
        );
        let bytes = mbox.as_bytes();
        let headers_end = mbox.find("\n\n").unwrap();
        for cut in 0..=bytes.len() {
            let got = sniffed(&bytes[..cut], "Inbox", false).family;
            if cut > headers_end {
                assert_eq!(got, Family::Mbox, "cut={cut}");
            }
        }
    }

    fn tar_header(name: &str) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// Archives are NAMED so the run can say what to do about them. A Takeout
    /// download is one `.zip` or `.tgz`; "binary content (unknown)" tells its
    /// owner nothing.
    #[test]
    fn archives_are_named_and_told_apart_from_text_that_mentions_them() {
        let tar = sniffed(
            &tar_header("Takeout/Mail/All mail.mbox"),
            "takeout-001.tar",
            false,
        );
        assert_eq!(tar.family, Family::Binary);
        assert_eq!(tar.binary_kind.as_deref(), Some("tar"));
        // The same 512 bytes reached through gzip (a .tgz): still a tar.
        let tgz = sniffed(&tar_header("Takeout/x"), "takeout-001.tgz", true);
        assert_eq!(tgz.binary_kind.as_deref(), Some("tar"));
        // `ustar` at offset 257 of a TEXT file, with no valid checksum: not a tar.
        let mut text = vec![b'a'; 512];
        text[257..262].copy_from_slice(b"ustar");
        assert_ne!(
            sniffed(&text, "essay.txt", false).binary_kind.as_deref(),
            Some("tar")
        );
        // Shorter than one header block: `get(..512)` is None, not a panic.
        assert_ne!(
            sniffed(&tar_header("x")[..300], "cut.tar", false)
                .binary_kind
                .as_deref(),
            Some("tar")
        );

        for (magic, kind) in [
            (&b"7z\xbc\xaf\x27\x1c\x00\x04rest"[..], "7z"),
            (&b"Rar!\x1a\x07\x01\x00rest"[..], "rar"),
            (&b"\xfd7zXZ\x00\x00\x04rest"[..], "xz"),
        ] {
            let s = sniffed(magic, "a.bin", false);
            assert_eq!(s.family, Family::Binary, "{kind}");
            assert_eq!(s.binary_kind.as_deref(), Some(kind));
        }
    }

    #[test]
    fn archive_advice_names_the_command_for_the_kind_in_hand() {
        let advice = |kind: &str, gz: bool| archive_advice(kind, gz).unwrap_or_default();
        for (kind, gz, command) in [
            ("zip", false, "unzip <file>"),
            ("tar", false, "tar -xf <file>"),
            ("tar", true, "tar -xzf <file>"),
            ("7z", false, "7z x <file>"),
            ("rar", false, "unrar x <file>"),
            ("xz", false, "xz -dk <file>"),
        ] {
            let text = advice(kind, gz);
            assert!(text.contains("extract it first"), "{kind}: {text}");
            assert!(text.contains(command), "{kind}: {text}");
            let opens = matches!(kind, "zip" | "tar");
            assert_eq!(
                text.contains("xerj autoindex <file>"),
                opens,
                "{kind}: {text}"
            );
        }
        // Not an archive: no advice, the ordinary "binary content (…)" stands.
        for kind in ["png", "pdf", "unknown", "", "設計"] {
            assert_eq!(archive_advice(kind, false), None, "{kind}");
        }
    }
}

#[cfg(test)]
mod zip_container_sniff_tests {
    use super::*;
    use std::io::Write;

    /// Write a zip with the named members to a temp dir and sniff it through
    /// the real read path. ODF and EPUB store `mimetype` uncompressed and first;
    /// fixtures do the same so the bounded read sees what a real file holds.
    fn sniff_zip(members: &[(&str, &str)]) -> Sniffed {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, content) in members {
            let method = if *name == "mimetype" {
                zip::CompressionMethod::Stored
            } else {
                zip::CompressionMethod::Deflated
            };
            let opts = zip::write::SimpleFileOptions::default().compression_method(method);
            z.start_file(*name, opts).unwrap();
            z.write_all(content.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        sniff(&path).unwrap()
    }

    fn kind(members: &[(&str, &str)]) -> (Family, Option<String>) {
        let sn = sniff_zip(members);
        (sn.family, sn.binary_kind)
    }

    fn binary(k: &str) -> (Family, Option<String>) {
        (Family::Binary, Some(k.into()))
    }

    /// An Office or OpenDocument file is a zip, but it is not an archive to
    /// unzip: before this, every container below except DOCX sniffed as
    /// `zip` and was junked with "extract it first (unzip <file>)".
    #[test]
    fn office_containers_are_named_by_their_main_part() {
        let ct = ("[Content_Types].xml", "<Types/>");
        assert_eq!(
            kind(&[ct, ("word/document.xml", "<w:document/>")]),
            (Family::Docx, None)
        );
        assert_eq!(
            kind(&[ct, ("xl/workbook.xml", "<workbook/>")]),
            (Family::Xlsx, None)
        );
        assert_eq!(kind(&[ct, ("xl/workbook.bin", "\u{1}")]), binary("xlsb"));
        assert_eq!(
            kind(&[ct, ("ppt/presentation.xml", "<p:presentation/>")]),
            (Family::Pptx, None)
        );
    }

    #[test]
    fn opendocument_and_epub_are_named_by_their_mimetype_member() {
        let odf = |mime: &'static str| {
            kind(&[
                ("mimetype", mime),
                ("content.xml", "<office:document-content/>"),
                ("META-INF/manifest.xml", "<manifest:manifest/>"),
            ])
        };
        assert_eq!(
            odf("application/vnd.oasis.opendocument.text"),
            binary("odt")
        );
        assert_eq!(
            odf("application/vnd.oasis.opendocument.spreadsheet"),
            binary("ods")
        );
        assert_eq!(
            odf("application/vnd.oasis.opendocument.presentation"),
            binary("odp")
        );
        assert_eq!(
            kind(&[
                ("mimetype", "application/epub+zip"),
                ("META-INF/container.xml", "<container/>"),
            ]),
            (Family::Epub, None)
        );
    }

    /// Everything else stays an archive, so the Takeout advice is unchanged:
    /// a zip of ordinary files, an unknown `mimetype`, and a `mimetype` member
    /// longer than the bounded read (which must not be mistaken for a match).
    #[test]
    fn other_zips_are_still_archives() {
        assert_eq!(
            kind(&[
                ("Takeout/Mail/All mail.mbox", "From x\n"),
                ("notes.txt", "hi")
            ]),
            binary("zip")
        );
        assert_eq!(
            kind(&[("mimetype", "application/vnd.oasis.opendocument.graphics")]),
            binary("zip")
        );
        let long = format!("application/epub+zip{}", " x".repeat(64));
        assert_eq!(kind(&[("mimetype", long.as_str())]), binary("zip"));
    }

    #[test]
    fn unsupported_documents_get_an_export_hint_not_archive_advice() {
        for k in ["xlsb", "odt", "ods", "odp"] {
            assert_eq!(archive_advice(k, false), None, "{k}");
            let advice = unsupported_document_advice(k).unwrap();
            assert!(
                advice.starts_with("unsupported document format (")
                    && advice.contains("to index it now"),
                "{k}: {advice}"
            );
            assert!(!advice.contains("unzip"), "{k}: {advice}");
        }
        assert!(unsupported_document_advice("xlsb")
            .unwrap()
            .contains("Excel binary workbook"));
        // The hint names the format autoindex extracts best for that kind of
        // document: a presentation saved as .pptx keeps one record per slide,
        // which a PDF export also gives but without the slide titles and notes.
        assert!(unsupported_document_advice("ods")
            .unwrap()
            .contains(".xlsx"));
        assert!(unsupported_document_advice("odp")
            .unwrap()
            .contains(".pptx"));
        for k in [
            "zip", "tar", "png", "docx", "pptx", "xlsx", "epub", "unknown", "",
        ] {
            assert_eq!(unsupported_document_advice(k), None, "{k}");
        }
    }
}

#[cfg(test)]
mod data_container_tests {
    use super::*;
    use std::io::Write;

    fn sniffed(bytes: &[u8], name: &str) -> Sniffed {
        let p = Path::new(name);
        sniff_bytes(bytes, p, p, false).unwrap()
    }

    /// Prefixes copied from real files: pyarrow 17 (Parquet snappy/zstd/none,
    /// Feather v2), a Chroma Parquet store, numpy.save, h5py, pickle.dumps.
    #[test]
    fn data_containers_are_named_from_real_file_prefixes() {
        for (bytes, kind) in [
            (&b"PAR1\x15\x04\x150\x15.rest"[..], "parquet"),
            (&b"PAR1\x15\x00\x15\x5crest"[..], "parquet"),
            (&b"ARROW1\x00\x00\xff\xffrest"[..], "arrow"),
            (&b"\x93NUMPY\x01\x00v\x00rest"[..], "npy"),
            (&b"\x89HDF\r\n\x1a\n\x00\x00rest"[..], "hdf5"),
            (&b"\x80\x02}q\x00X\x01\x00rest"[..], "pickle"),
            (&b"\x80\x05\x95\n\x00\x00\x00\x00rest"[..], "pickle"),
        ] {
            let s = sniffed(bytes, "data.bin");
            assert_eq!(s.family, Family::Binary, "{kind}");
            assert_eq!(s.binary_kind.as_deref(), Some(kind));
        }
        // A protocol-4 opcode without its FRAME, and protocol 0 (no header):
        // not claimed as pickles.
        for bytes in [&b"\x80\x04}rest of it"[..], &b"(dp0\nS'k'\nI1\ns."[..]] {
            assert_ne!(
                sniffed(bytes, "x.bin").binary_kind.as_deref(),
                Some("pickle")
            );
        }
    }

    #[test]
    fn a_zip_of_npy_members_is_an_npz() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("arrays.npz");
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            for m in ["x.npy", "y.npy"] {
                w.start_file(m, opts).unwrap();
                w.write_all(b"\x93NUMPY\x01\x00").unwrap();
            }
            w.finish().unwrap();
        }
        assert_eq!(sniff(&path).unwrap().binary_kind.as_deref(), Some("npz"));
    }

    #[test]
    fn data_containers_get_an_export_hint() {
        for k in ["parquet", "arrow", "npy", "npz", "hdf5"] {
            let advice = unsupported_data_advice(k).unwrap();
            assert!(
                advice.starts_with("unsupported data format (")
                    && advice.contains("to index it now"),
                "{k}: {advice}"
            );
        }
        let pickle = unsupported_data_advice("pickle").unwrap();
        assert!(pickle.contains("never loads pickles"), "{pickle}");
        for k in ["zip", "png", "xlsx", "unknown", ""] {
            assert_eq!(unsupported_data_advice(k), None, "{k}");
        }
    }
}

#[cfg(test)]
mod ole2_sniff_tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;

    /// Write a synthetic OLE2 compound file carrying exactly the named streams
    /// (each with a byte of content), and return its path inside `dir`. Built
    /// with cfb's own writer, so no real Office file is ever needed.
    fn write_ole2(dir: &tempfile::TempDir, file: &str, streams: &[&str]) -> std::path::PathBuf {
        let path = dir.path().join(file);
        {
            let mut comp = cfb::create(&path).unwrap();
            for name in streams {
                let mut s = comp.create_stream(name).unwrap();
                s.write_all(b"x").unwrap();
                s.flush().unwrap();
            }
            comp.flush().unwrap();
        }
        path
    }

    /// A `Workbook` stream inside an OLE2 container routes to `Xls`, by content
    /// and not by the file's extension.
    #[test]
    fn a_workbook_stream_is_detected_as_xls() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_ole2(&dir, "legacy.bin", &["Workbook"]);
        assert_eq!(sniff(&path).unwrap().family, Family::Xls);
        // The pre-BIFF8 name `Book` also counts.
        let path = write_ole2(&dir, "old.bin", &["Book"]);
        assert_eq!(sniff(&path).unwrap().family, Family::Xls);
    }

    /// A `WordDocument` stream routes to `Doc`.
    #[test]
    fn a_worddocument_stream_is_detected_as_doc() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_ole2(
            &dir,
            "report.bin",
            &["WordDocument", "\u{5}SummaryInformation"],
        );
        assert_eq!(sniff(&path).unwrap().family, Family::Doc);
    }

    /// Any other OLE2 container (PowerPoint, Visio, a 1C `.epf`, …) is named
    /// `ole2` and left for the skip report — never parsed, never a panic.
    #[test]
    fn an_unrecognised_ole2_container_is_named_but_not_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_ole2(&dir, "deck.bin", &["PowerPoint Document"]);
        let sn = sniff(&path).unwrap();
        assert_eq!(sn.family, Family::Binary);
        assert_eq!(sn.binary_kind.as_deref(), Some("ole2"));
    }

    /// The OLE2 magic followed by garbage (a truncated/crafted compound file)
    /// must classify as binary `ole2` without panicking or hanging.
    #[test]
    fn a_truncated_ole2_header_is_binary_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.bin");
        let mut bytes = OLE2_MAGIC.to_vec();
        bytes.extend_from_slice(&[0xFF; 600]); // nonsense header fields
        std::fs::write(&path, &bytes).unwrap();
        let sn = sniff(&path).unwrap();
        assert_eq!(sn.family, Family::Binary);
        assert_eq!(sn.binary_kind.as_deref(), Some("ole2"));
    }

    /// A `.ssc`-style spreadsheet export is a TEXT XML body, not an OLE2
    /// container, and must stay `Xml` — pinned so the new OLE2 routing (and any
    /// future "spreadsheet" heuristic) never steals it.
    #[test]
    fn an_ssc_xml_spreadsheet_body_stays_xml() {
        let body = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            "\n",
            r#"<spreadsheet-workbook-data version="2" generator="xerj">"#,
            "\n  <sheet name=\"Totals\"><row><cell>Region</cell><cell>Revenue</cell></row></sheet>\n",
            r#"</spreadsheet-workbook-data>"#,
        );
        let fam = sniff_bytes(
            body.as_bytes(),
            Path::new("export.ssc"),
            Path::new("export.ssc"),
            false,
        )
        .unwrap()
        .family;
        assert_eq!(fam, Family::Xml);
    }
}

#[cfg(test)]
mod template_sniff_tests {
    use super::*;

    fn family(body: &str, name: &str) -> Family {
        sniff_bytes(body.as_bytes(), Path::new(name), Path::new(name), false)
            .unwrap()
            .family
    }

    /// #2740: an Angular-style partial has no `<html>` or `<body>`, so the
    /// content check calls it XML; a `.html` or `.htm` name makes it HTML.
    #[test]
    fn an_html_fragment_is_html_not_xml() {
        let fragment = "<div class=\"widget\" *ngIf=\"items.length > 0 && !loading\">\n\
                        \x20 <input [(ngModel)]=\"query\" placeholder=\"search\">\n\
                        \x20 <span>{{ label }}</span>\n\
                        </div>\n";
        assert_eq!(family(fragment, "widget.component.html"), Family::Html);
        assert_eq!(family(fragment, "WIDGET.HTM"), Family::Html);
        assert_eq!(family(fragment, "widget.html.gz"), Family::Html);
        assert_eq!(family(fragment, "widget.xml"), Family::Xml);
        let page =
            "<!DOCTYPE html>\n<html><head><title>t</title></head><body><p>x</p></body></html>\n";
        assert_eq!(family(page, "index.html"), Family::Html);
    }

    /// #2740: a markup-first template is text under its own name, and the
    /// same bytes under a `.xml` name are still XML.
    #[test]
    fn a_markup_first_template_is_text_not_xml() {
        let template = "<div class=\"profile\">\n\
                        \x20 <% if @user && @user.admin? %>\n\
                        \x20   <%= link_to \"Admin\", admin_path %>\n\
                        \x20 <% end %>\n\
                        \x20 {{#if author}}<h1>{{ name }}</h1>{{/if}}\n\
                        \x20 {% for item in menu %}<a href=\"{{ item.url }}\">x</a><br>{% endfor %}\n\
                        </div>\n";
        assert_eq!(family(template, "profile.xml"), Family::Xml);
        for ext in [
            "hbs",
            "handlebars",
            "mustache",
            "ejs",
            "erb",
            "jsp",
            "aspx",
            "cshtml",
            "razor",
            "twig",
            "jinja",
            "jinja2",
            "j2",
            "njk",
            "liquid",
            "astro",
            "marko",
            "riot",
            "ERB",
        ] {
            let fam = family(template, &format!("profile.{ext}"));
            assert!(
                matches!(fam, Family::TxtLines | Family::TxtProse),
                ".{ext} sniffed as {fam:?}"
            );
        }
        let fam = family(template, "profile.html.erb.GZ");
        assert!(
            matches!(fam, Family::TxtLines | Family::TxtProse),
            ".erb.gz sniffed as {fam:?}"
        );
    }

    /// The name only replaces an XML verdict. A template that is a full page
    /// keeps HTML, and one that opens with a directive keeps what it had.
    #[test]
    fn a_template_name_only_overrides_xml() {
        let page = "<!DOCTYPE html>\n<html><body>{{ title }}</body></html>\n";
        assert_eq!(family(page, "layout.hbs"), Family::Html);
        let json = "{\n  \"name\": \"{{ app_name }}\",\n  \"port\": 8080\n}\n";
        assert_eq!(family(json, "config.json.j2"), family(json, "config.json"));
    }

    /// Real XML keeps the XML path: data files, XAML, plain SVG. XHTML with
    /// its `<html>` root is HTML, as before.
    #[test]
    fn real_xml_keeps_its_family() {
        let xml = "<?xml version=\"1.0\"?>\n<settings>\n  <feature name=\"a\">on</feature>\n</settings>\n";
        assert_eq!(family(xml, "settings.xml"), Family::Xml);
        let xaml = "<Window x:Class=\"App.Main\"\n  xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\">\n  <Grid><Button Content=\"OK\"/></Grid>\n</Window>\n";
        assert_eq!(family(xaml, "Main.xaml"), Family::Xml);
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\">\n  <path d=\"M12 2L2 7z\"/>\n  <title>logo</title>\n</svg>\n";
        assert_eq!(family(svg, "logo.svg"), Family::Xml);
        let xhtml = "<?xml version=\"1.0\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\">\n<body><p>x</p></body>\n</html>\n";
        assert_eq!(family(xhtml, "page.xhtml"), Family::Html);
    }

    #[test]
    fn multi_dialect_sql_files_distinguish_schema_from_dump() {
        let ddl = "CREATE TABLE orders (\n  id BIGINT PRIMARY KEY,\n  total NUMERIC NOT NULL\n);\n";
        let dump = "CREATE TABLE orders (id INT);\nINSERT INTO orders VALUES (1);\n";
        for ext in [
            "sql", "pgsql", "psql", "plsql", "tsql", "ddl", "dml", "cql", "PGSQL",
        ] {
            assert_eq!(
                family(ddl, &format!("schema.{ext}")),
                Family::Code,
                "DDL .{ext} must classify as Code"
            );
            assert_eq!(
                family(dump, &format!("backup.{ext}")),
                Family::SqlDump,
                "Dump .{ext} must stay SqlDump"
            );
            assert!(is_sql_filename(Path::new(&format!("backup.{ext}.gz"))));
        }
    }

    #[test]
    fn extensionless_build_and_container_files_classify_as_code_when_text() {
        let text = "FROM rust:1.84-slim\nWORKDIR /app\nRUN cargo build --release\n";
        for name in [
            "Dockerfile",
            "Dockerfile.prod",
            "Dockerfile.alpine",
            "Containerfile",
            "Makefile",
            "GNUmakefile",
            "Justfile",
            "justfile",
            "CMakeLists.txt",
            "BUILD",
            "BUILD.bazel",
            "WORKSPACE",
            "WORKSPACE.bazel",
        ] {
            assert_eq!(
                family(text, name),
                Family::Code,
                "{name} must classify as Code when text"
            );
        }
        // Binary payload with a special code filename must stay Binary.
        let dir = tempfile::tempdir().unwrap();
        let elf = dir.path().join("Makefile");
        std::fs::write(
            &elf,
            b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        )
        .unwrap();
        assert_eq!(sniff(&elf).unwrap().family, Family::Binary);
    }

    #[test]
    fn valid_toml_manifests_classify_as_toml_and_invalid_falls_through() {
        let cargo = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                     [dependencies]\nserde = { version = \"1\", features = [\"a\", \"b\", \"c\"] }\n";
        for name in [
            "Cargo.toml",
            "pyproject.toml",
            "rust-toolchain.toml",
            "fly.toml",
            "wrangler.toml",
        ] {
            assert_eq!(family(cargo, name), Family::Toml, "{name} must be Toml");
        }
        // Misnamed plain prose in a `.toml` file does not parse as TOML and falls through.
        let prose = "This is not a valid TOML file at all.\nJust some ordinary prose lines.\n";
        assert_ne!(family(prose, "notes.toml"), Family::Toml);
    }

    #[test]
    fn technical_docs_with_headings_stay_txt_prose() {
        let rst = "Title\n=====\n\nShort line.\n\nSection\n-------\n\nMore text.\n";
        assert_eq!(family(rst, "guide.rst"), Family::TxtProse);

        let adoc = "= Guide\n\n== Install\n\nRun make.\n\n=== Linux\n\nUse curl.\n";
        assert_eq!(family(adoc, "guide.adoc"), Family::TxtProse);
        assert_eq!(family(adoc, "guide.asciidoc"), Family::TxtProse);

        let org = "* Architecture\nShort note.\n** Storage\na,b,c\nd,e,f\n";
        assert_eq!(family(org, "design.org"), Family::TxtProse);

        let tex = "\\chapter{Intro}\nShort.\n\\section{Design}\nDetails.\n\\subsection{API}\nOk.\n";
        assert_eq!(family(tex, "paper.tex"), Family::TxtProse);
    }

    #[test]
    fn short_semicolon_sql_migration_is_code_not_csv() {
        let sql = "ALTER TABLE billing_accounts ADD COLUMN vat_tax_id TEXT;\n\
                   ALTER TABLE billing_accounts ADD CONSTRAINT chk_plan_tier CHECK (plan_tier IN ('free','pro','enterprise'));\n";
        assert_eq!(family(sql, "002_add_tax_id.sql"), Family::Code);
    }
}
