//! FreeBSD's advisory format, 1996 to today: signed text with a header table, numbered sections and a table of the
//! commits that fixed each branch. The table names CVS revisions, then Subversion revisions, then git hashes.

use super::format::AdvisoryFormat;
use super::patch::parse_patch;
use super::pytext::{collapse, decode_text_file, group, re, rstrip, strip};
use super::{Advisory, CorrectedDate, Correction, RevisionKind};

/// Where the advisories are listed, and the prefix of each one's address.
pub(super) const LIST_URL: &str = "https://www.freebsd.org/security/advisories/";
/// Where patches are served today; old advisories name servers that are gone.
pub(super) const PATCH_URL: &str = "https://security.FreeBSD.org/patches/";

/// The advisory format of the FreeBSD project.
pub struct FreeBsd;

/// An advisory id such as `SA-26:103.ptrace`, ordered by year and number.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdKey {
    pub year: i32,
    pub number: u32,
    pub id: String,
}

/// The sort key of an id, or `None` when it is not one. An id is used in file names, so it may not hold a `/`.
pub fn id_key(id: &str) -> Option<IdKey> {
    let m = re!(r"^SA-([0-9]{2}):([0-9]{1,9})(?:\.[^/\x00]*)?$").captures(id)?;
    let yy: i32 = m[1].parse().ok()?;
    let year = if yy > 50 { 1900 + yy } else { 2000 + yy };
    Some(IdKey {
        year,
        number: m[2].parse().ok()?,
        id: id.to_owned(),
    })
}

impl AdvisoryFormat for FreeBsd {
    fn file_name(&self, id: &str) -> String {
        format!("FreeBSD-{id}.asc")
    }

    fn id_of(&self, file_name: &str) -> Option<IdKey> {
        id_key(file_name.strip_prefix("FreeBSD-")?.strip_suffix(".asc")?)
    }

    fn parse(&self, id: &IdKey, bytes: &[u8]) -> Advisory {
        parse(id, &decode_text_file(bytes))
    }

    fn kernel_prefix(&self) -> &str {
        "sys/"
    }

    fn is_noise(&self, path: &str) -> bool {
        // Every advisory bumps the patch level and the upgrade notes.
        matches!(path.rsplit('/').next(), Some("UPDATING" | "newvers.sh"))
    }
}

const HEADER: &str = r"^(Topic|Category|Modules?|Announced|Reissued|Revised|Credits?|Affects|Corrected|CVE Name|CVE|CVE Names|FreeBSD only|Vendor status|Patches|Source|Bugtraq Id|Reference|Special [Nn]ote|Notes?|NOTE|Obtained from)[ \t]*:[ \t]*(.*)$";

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Background,
    Problem,
    Impact,
    Correction,
    Solution,
    Other,
}

fn section(title: &str) -> Option<Section> {
    let title = title.to_lowercase();
    Some(match title.trim_end_matches('.') {
        "background" => Section::Background,
        "problem description" => Section::Problem,
        "impact" => Section::Impact,
        "correction details" => Section::Correction,
        "solution" | "solution(s)" => Section::Solution,
        "workaround" | "workarounds" | "references" | "revision history" | "patch" => {
            Section::Other
        }
        _ => return None,
    })
}

/// Header fields in the order they appear; a field can have several lines.
#[derive(Default)]
struct Header(Vec<(String, Vec<String>)>);

impl Header {
    fn lines(&self, key: &str) -> &[String] {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map_or(&[], |(_, v)| v)
    }

    fn has(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| k == key)
    }

    fn push(&mut self, key: &str, line: &str) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => v.push(line.to_owned()),
            None => self.0.push((key.to_owned(), vec![line.to_owned()])),
        }
    }

    fn one(&self, key: &str) -> String {
        strip(&collapse(&self.lines(key).join(" "))).to_owned()
    }

    /// Move the lines that match `is_misplaced` from one field to another.
    fn move_lines(&mut self, from: usize, to: &str, is_misplaced: impl Fn(&str) -> bool) -> bool {
        let (moved, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.0[from].1)
            .into_iter()
            .partition(|l| is_misplaced(l));
        self.0[from].1 = kept;
        let any = !moved.is_empty();
        if any {
            self.0.push((to.to_owned(), moved));
        }
        any
    }
}

/// The signed text without the signature and its escaping.
fn unwrap_pgp(text: &str) -> String {
    let start = re!(r"(?s)\A.*?-----BEGIN PGP SIGNED MESSAGE-----\n(?:\w+:[^\n]*\n)*\n")
        .find(text)
        .map_or(0, |m| m.end());
    let text = &text[start..];
    let end = text
        .find("-----BEGIN PGP SIGNATURE-----")
        .unwrap_or(text.len());
    // PGP writes a line that starts with "-" as "- -".
    re!(r"(?m)^- -").replace_all(&text[..end], "-").into_owned()
}

/// Every line trimmed, at most one blank line in a row.
fn squeeze(lines: &[&str]) -> String {
    let text = lines
        .iter()
        .map(|l| strip(l))
        .collect::<Vec<_>>()
        .join("\n");
    strip(&re!(r"\n{3,}").replace_all(&text, "\n\n")).to_owned()
}

/// The first date in `text` as `YYYY-MM-DD`, and the time after it.
fn find_date(text: &str) -> Option<(String, &str)> {
    let m = re!(
        r"([0-9]{4})[-/]([0-9][0-9]?)[-/]([0-9][0-9]?)(?:\s+([0-9]{2}:[0-9]{2}(?::[0-9]{2})?))?"
    )
    .captures(text)?;
    Some((
        format!("{}-{:0>2}-{:0>2}", &m[1], &m[2], &m[3]),
        group(&m, 4),
    ))
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn parse(id: &IdKey, raw: &str) -> Advisory {
    let text = unwrap_pgp(raw);
    let mut header = Header::default();
    let mut field: Option<String> = None;
    let mut section_now = None;
    let mut body: Vec<(Section, &str)> = Vec::new();
    for line in text.split('\n') {
        let heading = re!(r"^ {0,3}(0|[IVX]+)\.[ \t]+(\S.*?)\s*$")
            .captures(line)
            .and_then(|m| section(&m[2]));
        if heading.is_some() {
            section_now = heading;
        } else if let Some(s) = section_now {
            body.push((s, line));
        } else if let Some(m) = re!(HEADER).captures(line) {
            let key = m[1].to_lowercase();
            header.push(&key, &m[2]);
            field = Some(key);
        } else if line.starts_with("===")
            || strip(line).is_empty()
            || line.starts_with("For general information")
        {
            field = None;
        } else if let Some(key) = field.as_ref().filter(|_| re!(r"^[ \t]+\S").is_match(line)) {
            header.push(key, strip(line));
        }
    }

    // Two advisories omit a header keyword, which leaves the field's lines in the field above.
    if !header.has("corrected") {
        if let Some(i) = header.0.iter().position(|(k, _)| k == "affects") {
            header.move_lines(i, "corrected", |l| re!(r"^\d{4}-\d\d-\d\d ").is_match(l));
        }
    }
    if !header.has("affects") {
        for i in 0..header.0.len() {
            if header.move_lines(i, "affects", |l| l.starts_with("All supported versions")) {
                break;
            }
        }
    }

    let part = |s: Section| {
        body.iter()
            .filter(|(x, _)| *x == s)
            .map(|(_, l)| *l)
            .collect::<Vec<_>>()
    };
    // Old advisories list the corrected files under "Solution".
    let corrections =
        parse_corrections(&[part(Section::Correction), part(Section::Solution)].concat());
    let category = header.one("category").to_lowercase();
    let first_of = |keys: [&str; 2]| keys.iter().map(|k| header.one(k)).find(|v| !v.is_empty());
    Advisory {
        year: id.year,
        title: header.one("topic"),
        category: match category.as_str() {
            "port" => "ports".into(),
            "core and ports" | "core/ports" | "core,ports" => "core, ports".into(),
            _ => category,
        },
        module: first_of(["module", "modules"]).unwrap_or_else(|| {
            id.id
                .split_once('.')
                .map_or("", |(_, name)| name)
                .to_owned()
        }),
        announced: find_date(&header.one("announced")).map_or(String::new(), |(date, _)| date),
        credits: first_of(["credits", "credit"]).unwrap_or_default(),
        cve: cves(&header, &text),
        affects: header.one("affects"),
        background: squeeze(&part(Section::Background)),
        problem: squeeze(&part(Section::Problem)),
        impact: squeeze(&part(Section::Impact)),
        corrected: corrections,
        corrected_dates: header
            .lines("corrected")
            .iter()
            .map(|l| corrected_date(l))
            .collect(),
        patch_urls: patch_urls(&text),
        has_inline_patch: !parse_patch(&text).is_empty(),
        id: id.id.clone(),
        text,
    }
}

fn cves(header: &Header, text: &str) -> Vec<String> {
    let re = re!(r"\b(?:CVE|CAN)-(\d{4}-\d{4,})\b");
    let named = [
        header.lines("cve name"),
        header.lines("cve"),
        header.lines("cve names"),
    ]
    .concat()
    .join(" ");
    let scope = if re.is_match(&named) { &named } else { text };
    let mut out = Vec::new();
    for m in re.captures_iter(scope) {
        push_unique(&mut out, format!("CVE-{}", &m[1]));
    }
    out
}

fn patch_urls(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for m in re!(r#"(?:https?|ftp)://[^\s<>"']+"#).find_iter(text) {
        let url = m.as_str().trim_end_matches(['.', ',', ';', ')']);
        if url.contains("/patches/") && ![".asc", ".sig", "/"].iter().any(|end| url.ends_with(end))
        {
            push_unique(&mut out, url.to_owned());
        }
    }
    out
}

/// `2019-02-05 18:07:45 UTC (releng/12.0, 12.0-RELEASE-p3)`
fn corrected_date(line: &str) -> CorrectedDate {
    let (date, time) = find_date(line).unwrap_or_default();
    let place = re!(r"\(([^,()]+?)(?:,\s*([^)]*))?\)").captures(line);
    CorrectedDate {
        date: if time.is_empty() {
            date
        } else {
            format!("{date} {time}")
        },
        branch: place
            .as_ref()
            .map_or(String::new(), |m| normalize_branch(&m[1])),
        release: place.as_ref().map_or("", |m| strip(group(m, 2))).to_owned(),
        text: line.to_owned(),
    }
}

/// CVS tags and marketing names -> the branch name used in the git repository.
pub(super) fn normalize_branch(name: &str) -> String {
    let b = strip(name).trim_matches('/');
    if let Some(m) = re!(r"^RELENG_(\d+)_(\d+)(?:_(\d+))?(?:_RELEASE)?$").captures(b) {
        let patch = m
            .get(3)
            .map_or(String::new(), |p| format!(".{}", p.as_str()));
        return format!("releng/{}.{}{patch}", &m[1], &m[2]);
    }
    if let Some(m) = re!(r"^RELENG_(\d+)$").captures(b) {
        return format!("stable/{}", &m[1]);
    }
    let upper = b.to_uppercase();
    if matches!(upper.as_str(), "HEAD" | "CURRENT" | "MAIN") || upper.ends_with("-CURRENT") {
        return "main".into();
    }
    match re!(r"^(?:FreeBSD )?(\d+)(?:\.\d+)?-STABLE$").captures(b) {
        Some(m) => format!("stable/{}", &m[1]),
        None => b.to_owned(),
    }
}

fn cvs_path(path: &str) -> String {
    path.strip_prefix("src/").unwrap_or(path).to_owned()
}

/// Read the table of corrections. CVS tables print a path, then one line per branch; later ones print
/// `branch/ revision` pairs.
fn parse_corrections(lines: &[&str]) -> Vec<Correction> {
    let mut out = Vec::new();
    // The CVS branch and file the next revision belongs to.
    let (mut branch, mut path) = (String::new(), String::new());
    for line in lines {
        let line = rstrip(line).replace('\t', "        ");
        let x = strip(&line);
        if let Some(m) = re!(r"^((?:stable|releng|head|main|current)/?[\w./-]*?)/?\s+(r?\d{5,6}|[0-9a-f]{12,40})\b(?:\s+(\S+-n\d+))?").captures(x) {
            let revision = &m[2];
            let all_digits = revision.chars().all(|c| c.is_ascii_digit());
            if !(all_digits && revision.len() > 6) {
                let branch = normalize_branch(m[1].trim_end_matches('/'));
                out.push(if re!(r"^r?\d{5,6}$").is_match(revision) {
                    let rev = format!("r{}", revision.trim_start_matches('r'));
                    Correction { kind: RevisionKind::Svn, branch, rev, ..Correction::default() }
                } else {
                    let (hash, rev) = (revision.to_owned(), group(&m, 3).to_owned());
                    Correction { kind: RevisionKind::Git, branch, hash, rev, ..Correction::default() }
                });
                continue;
            }
        }
        let heading = re!(r"^(RELENG_\w+|HEAD|TRUNK|CURRENT|MAIN)(?:\s+\([^)]*\))?$")
            .captures(x)
            .or_else(|| re!(r"\(tag: (RELENG_\w+|HEAD)\)$").captures(x));
        if let Some(m) = heading {
            branch = normalize_branch(&m[1]);
        }
        if let Some(m) = re!(r"^((?:src|ports|doc)/\S+|[a-z][\w.-]*(?:/[\w.:+-]+)+)$").captures(x) {
            path = m[1].to_owned();
            continue;
        }
        let cvs = |branch: String, rev: &str, path: &str| Correction {
            kind: RevisionKind::Cvs,
            branch,
            rev: rev.to_owned(),
            path: cvs_path(path),
            ..Correction::default()
        };
        if let Some(m) =
            re!(r"^(RELENG_\w+|HEAD|TRUNK|CURRENT|MAIN)(?:\s+\([^)]*\))?\s+(\d+(?:\.\d+)+)$")
                .captures(x)
                .filter(|_| !path.is_empty())
        {
            out.push(cvs(normalize_branch(&m[1]), &m[2], &path));
            continue;
        }
        if let Some(m) =
            re!(r"^((?:src|ports)/\S+|[a-z][\w.-]*(?:/[\w.:+-]+)+)\s+(\d+(?:\.\d+)+)$").captures(x)
        {
            let branch = if m[1].starts_with("ports/") {
                "ports"
            } else {
                &branch
            };
            out.push(cvs(branch.to_owned(), &m[2], &m[1]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(id: &str, text: &str) -> Advisory {
        FreeBsd.parse(&id_key(id).unwrap(), text.as_bytes())
    }

    #[test]
    fn ids_sort_by_year() {
        let mut ids =
            ["SA-26:103.x", "SA-00:01.y", "SA-96:01.z", "SA-26:9.x"].map(|i| id_key(i).unwrap());
        ids.sort();
        assert_eq!(
            ids.map(|k| k.id),
            ["SA-96:01.z", "SA-00:01.y", "SA-26:9.x", "SA-26:103.x"]
        );
        for bad in [
            "SA-1:01.x",
            "x",
            "SA-01:01./etc/passwd",
            "SA-01:01x",
            "SA-01:99999999999.x",
        ] {
            assert_eq!(id_key(bad), None, "{bad}");
        }
        assert_eq!(
            FreeBsd
                .id_of("FreeBSD-SA-01:39.tcp-isn.asc")
                .unwrap()
                .number,
            39
        );
        assert_eq!(FreeBsd.id_of("README"), None);
    }

    #[test]
    fn signed_advisory() {
        let a = read(
            "SA-19:15.mqueuefs",
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\n\
             =====\nFreeBSD-SA-19:15.mqueuefs      Security Advisory\n\n\
             Topic:          Reference count overflow in\n                mqueue file system\n\n\
             Category:       core\nModule:         kernel\nAnnounced:      2019-7-24\n\
             Corrected:      2019-07-23 21:12:32 UTC (stable/12, 12.0-STABLE)\n\
             \x20               2019-07-24 12:57:49 UTC (RELENG_11_2, 11.2-RELEASE-p12)\n\
             CVE Name:       CVE-2019-5603\n\nFor general information see x\n\n\
             I.   Background\n\nmqueuefs\n\n\n\nqueues.\n\n\
             II.  Problem Description\n\n- -- a dash and CVE-2001-0001\n\n\
             V.   Solution\n\nfetch https://security.FreeBSD.org/patches/SA-19:15/mqueuefs.patch.\n\
             fetch https://security.FreeBSD.org/patches/SA-19:15/mqueuefs.patch.asc\n\n\
             VI.  Correction details\n\n\
             Branch/path                 Revision\nstable/12/                  r350261\n\
             releng/11.2/     abcdef012345  stable/11-n246\n\
             -----BEGIN PGP SIGNATURE-----\nII. Impact\n\nnot text\n",
        );
        assert_eq!(a.title, "Reference count overflow in mqueue file system");
        assert_eq!(
            (a.announced.as_str(), a.year, a.module.as_str()),
            ("2019-07-24", 2019, "kernel")
        );
        assert_eq!(a.cve, ["CVE-2019-5603"]);
        assert_eq!(
            (a.background.as_str(), a.impact.as_str()),
            ("mqueuefs\n\nqueues.", "")
        );
        assert_eq!(a.problem, "-- a dash and CVE-2001-0001");
        assert_eq!(
            a.patch_urls,
            ["https://security.FreeBSD.org/patches/SA-19:15/mqueuefs.patch"]
        );
        assert_eq!(a.corrected_dates[1].branch, "releng/11.2");
        assert_eq!(
            (
                a.corrected_dates[0].date.as_str(),
                a.corrected_dates[0].release.as_str()
            ),
            ("2019-07-23 21:12:32", "12.0-STABLE")
        );
        assert_eq!(
            (a.corrected[0].kind, a.corrected[0].rev.as_str()),
            (RevisionKind::Svn, "r350261")
        );
        assert_eq!(
            (a.corrected[1].hash.as_str(), a.corrected[1].rev.as_str()),
            ("abcdef012345", "stable/11-n246")
        );
    }

    #[test]
    fn cvs_tables() {
        let rows = |text: &str| -> Vec<(String, String, String)> {
            parse_corrections(&text.split('\n').collect::<Vec<_>>())
                .into_iter()
                .map(|c| (c.branch, c.rev, c.path))
                .collect()
        };
        let row = |b: &str, r: &str, p: &str| (b.to_owned(), r.to_owned(), p.to_owned());
        assert_eq!(
            rows("RELENG_4\n  src/sys/kern/a.c         1.2.2.3\nsrc/UPDATING\n  HEAD   1.9\n  RELENG_4_7 (x)  1.1.1.1"),
            [row("stable/4", "1.2.2.3", "sys/kern/a.c"), row("main", "1.9", "UPDATING"), row("releng/4.7", "1.1.1.1", "UPDATING")]
        );
        assert_eq!(
            rows("ports/x/Makefile 1.4"),
            [row("ports", "1.4", "ports/x/Makefile")]
        );
        assert!(rows("release 1.2").is_empty());
    }

    #[test]
    fn missing_header_keywords() {
        let a = read("SA-05:01.x", "Topic: t\nAffects: All\n  2005-01-02 03:04 UTC (RELENG_5)\nCredits: me\n  All supported versions of x\n");
        assert_eq!(
            (a.affects.as_str(), a.credits.as_str()),
            ("All", "me All supported versions of x")
        );
        assert_eq!(a.corrected_dates[0].branch, "stable/5");
        let a = read("SA-05:01.x", "Credits: me\n  All supported versions of x\n");
        assert_eq!(
            (a.affects.as_str(), a.credits.as_str()),
            ("All supported versions of x", "me")
        );
    }

    #[test]
    fn any_bytes_are_accepted() {
        for text in [
            "",
            "I.  Impact",
            "Topic:\n\u{a0}x",
            "stable/ 123456",
            "HEAD\n\t1.1",
            "(,)",
            "Corrected: (é,)",
        ] {
            read("SA-05:01.x", text);
            FreeBsd.parse(
                &id_key("SA-05:01").unwrap(),
                &[text.as_bytes(), b"\xff\xfe\r"].concat(),
            );
        }
    }
}
