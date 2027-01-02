//! Words, lines and paths, as the evidence rankers read them.

const STOP: &[&str] = &[
    "a", "about", "actually", "after", "against", "all", "also", "an", "and", "any", "are", "as",
    "at", "back", "be", "because", "been", "before", "being", "between", "but", "by", "can",
    "code", "could", "did", "do", "does", "doing", "done", "down", "during", "each", "end", "even",
    "every", "exact", "exactly", "file", "files", "for", "from", "get", "gets", "give", "given",
    "had", "happen", "happens", "has", "have", "how", "if", "in", "instead", "into", "is", "it",
    "its", "just", "kind", "line", "lines", "made", "make", "makes", "many", "may", "me", "more",
    "most", "much", "my", "need", "needs", "new", "no", "not", "now", "of", "off", "on", "once",
    "one", "only", "onto", "or", "other", "our", "out", "over", "own", "per", "rather", "really",
    "same", "say", "says", "see", "sees", "set", "should", "so", "some", "still", "such", "take",
    "takes", "than", "that", "the", "their", "them", "then", "there", "these", "they", "this",
    "those", "through", "to", "too", "two", "under", "until", "up", "upon", "us", "use", "used",
    "uses", "using", "value", "very", "via", "want", "was", "way", "we", "what", "when", "where",
    "whether", "which", "while", "who", "whose", "why", "will", "with", "within", "without",
    "would", "yet", "you", "your",
];

/// `w` without a common English ending, so `spends` finds `spend`.
pub fn stem(w: &str) -> &str {
    if w.is_ascii() {
        for s in [
            "ations", "ation", "ingly", "ings", "ing", "ions", "ion", "ies", "ied", "ers", "er",
            "es", "ed", "ly", "s", "e",
        ] {
            if w.len() >= s.len() + 4 && w.ends_with(s) {
                return &w[..w.len() - s.len()];
            }
        }
    }
    w
}

/// Call `f` with every lower-cased word part of `text`: `maxOpen_files2` is
/// `max`, `open`, `files`, `2`.
pub fn for_parts(text: &str, mut f: impl FnMut(&str)) {
    fn emit(word: &mut String, f: &mut impl FnMut(&str)) {
        if word.chars().nth(1).is_some() {
            f(word);
        }
        word.clear();
    }
    let mut word = String::new();
    let mut prev = ' ';
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_alphanumeric() {
            emit(&mut word, &mut f);
            prev = ' ';
            continue;
        }
        let next_lower = chars.peek().is_some_and(|n| n.is_lowercase());
        let camel =
            c.is_uppercase() && (prev.is_lowercase() || (prev.is_uppercase() && next_lower));
        if !word.is_empty() && (camel || c.is_numeric() != prev.is_numeric()) {
            emit(&mut word, &mut f);
        }
        word.extend(c.to_lowercase());
        prev = c;
    }
    emit(&mut word, &mut f);
}

/// The words of a request that a search is about: stop words removed, order
/// kept.
pub fn content_words(query: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for w in query.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))) {
        let w = w.trim_matches(['.', '-']);
        if w.chars().nth(1).is_some()
            && !STOP.contains(&w.to_lowercase().as_str())
            && !out.contains(&w)
        {
            out.push(w);
        }
    }
    out
}

/// The distinct stems of a request's content words, at most 64: a text's
/// words are held as one bit each ([`Stems::mask`]).
#[derive(Debug, Clone, Default)]
pub struct Stems {
    pub words: Vec<String>,
    index: std::collections::HashMap<String, u32>,
}

impl Stems {
    pub fn of(query: &str) -> Stems {
        let mut s = Stems::default();
        for_parts(query, |p| {
            let w = stem(p);
            if !STOP.contains(&p)
                && !STOP.contains(&w)
                && s.words.len() < 64
                && !s.index.contains_key(w)
            {
                s.index.insert(w.to_string(), s.words.len() as u32);
                s.words.push(w.to_string());
            }
        });
        s
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// The request's words `text` holds, one bit per word.
    pub fn mask(&self, text: &str) -> u64 {
        let mut m = 0;
        for_parts(text, |p| {
            if let Some(&i) = self.index.get(stem(p)) {
                m |= 1 << i;
            }
        });
        m
    }
}

/// The part of a request's words `mask` holds, each weighing its rarity.
#[derive(Debug, Clone, Default)]
pub struct Rarity {
    weight: Vec<f64>,
    total: f64,
}

impl Rarity {
    /// `masks`: the word masks of the texts the rarity is counted over.
    pub fn over(stems: &Stems, masks: impl Iterator<Item = u64>) -> Rarity {
        let mut df = vec![0usize; stems.words.len()];
        let mut n = 0usize;
        for m in masks {
            n += 1;
            for (i, d) in df.iter_mut().enumerate() {
                *d += (m >> i & 1) as usize;
            }
        }
        let weight: Vec<f64> = df
            .iter()
            .map(|&d| (1.0 + n as f64 / (1 + d) as f64).ln())
            .collect();
        let total = weight.iter().sum();
        Rarity { weight, total }
    }

    pub fn part(&self, mask: u64) -> f64 {
        if self.total <= 0.0 {
            return 0.0;
        }
        let held: f64 = self
            .weight
            .iter()
            .enumerate()
            .filter(|(i, _)| mask >> i & 1 == 1)
            .map(|(_, w)| w)
            .sum();
        held / self.total
    }
}

/// A line that is a comment in one of the usual syntaxes.
pub fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    ["//", "/*", "*", "--", ";", "\"\"\"", "<!--"]
        .iter()
        .any(|p| t.starts_with(p))
        || (t.starts_with('#') && !t.starts_with("#[") && !is_preprocessor(t))
}

/// `#define`, `#include`, `#if…`: code, not a `#` comment.
fn is_preprocessor(t: &str) -> bool {
    let t = t[1..].trim_start();
    ["define", "include", "if", "el", "endif", "undef", "pragma"]
        .iter()
        .any(|k| t.starts_with(k))
}

/// `#[attribute]` or `@decorator`.
pub fn is_attribute(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("#[")
        || t.strip_prefix('@')
            .is_some_and(|r| r.starts_with(|c: char| c.is_alphabetic() || c == '_'))
}

/// A line that declares something, by its first words.
pub fn is_declaration(line: &str) -> bool {
    let mut t = line.trim_start();
    if let Some(r) = t.strip_prefix("pub") {
        t = r.trim_start();
        if t.starts_with('(') {
            t = t.split_once(')').map_or(t, |(_, r)| r).trim_start();
        }
    }
    loop {
        let before = t;
        for p in ["export ", "default ", "async ", "unsafe ", "static "] {
            // `static NAME` declares; `static fn` / `static int f()` qualify.
            if p == "static " && !t.contains('(') {
                continue;
            }
            t = t.strip_prefix(p).unwrap_or(t);
        }
        if t == before {
            break;
        }
    }
    [
        "const ",
        "static ",
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "type ",
        "mod ",
        "def ",
        "class ",
        "function ",
        "func ",
        "interface ",
        "macro_rules!",
        "#define ",
    ]
    .iter()
    .any(|k| t.starts_with(k))
}

fn lower_ext(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Tests, benches, examples and fixtures.
pub fn is_test_path(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    let name = low.rsplit('/').next().unwrap_or(&low);
    let stem = name.split('.').next().unwrap_or(name);
    low.split('/').any(|d| {
        matches!(
            d,
            "test"
                | "tests"
                | "__tests__"
                | "benches"
                | "benchmarks"
                | "examples"
                | "fixtures"
                | "testdata"
        )
    }) || matches!(stem, "test" | "tests")
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || stem.ends_with("_spec")
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// Prose.
pub fn is_doc_path(path: &str) -> bool {
    matches!(
        lower_ext(path).as_str(),
        "md" | "mdx" | "markdown" | "txt" | "rst" | "adoc"
    )
}

/// Records, dumps and generated files.
pub fn is_data_path(path: &str) -> bool {
    matches!(
        lower_ext(path).as_str(),
        "json"
            | "jsonl"
            | "ndjson"
            | "csv"
            | "tsv"
            | "sql"
            | "lock"
            | "svg"
            | "html"
            | "htm"
            | "log"
            | "prebuilt"
            | "map"
    )
}

/// Configuration.
pub fn is_config_path(path: &str) -> bool {
    matches!(
        lower_ext(path).as_str(),
        "toml" | "yaml" | "yml" | "ini" | "cfg"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_split_at_case_digits_and_underscores_and_lose_endings() {
        assert_eq!(
            Stems::of("How does maxOpenFiles limit HTTPServer retries_2x flushing?").words,
            ["max", "open", "limit", "http", "serv", "retr", "flush"]
        );
        assert_eq!(stem("spends"), "spend");
        assert_eq!(stem("used"), "used");
    }

    #[test]
    fn a_mask_has_a_bit_for_each_word_of_the_request_a_text_holds() {
        let s = Stems::of("cache lease timeout");
        assert_eq!(s.mask("leaseTimeouts"), 0b110);
        assert_eq!(s.mask("nothing"), 0);
        assert!(Stems::of("what is it").is_empty());
    }

    #[test]
    fn a_rare_word_weighs_more_than_a_common_one() {
        let s = Stems::of("cache lease");
        let masks = [0b01, 0b01, 0b01, 0b11];
        let r = Rarity::over(&s, masks.into_iter());
        assert!(r.part(0b10) > r.part(0b01));
        assert!((r.part(0b11) - 1.0).abs() < 1e-9);
        assert_eq!(r.part(0), 0.0);
    }

    #[test]
    fn content_words_keep_names_whole_and_drop_small_words() {
        assert_eq!(
            content_words("How does `index.max_docs` limit the re-index? See x."),
            ["index.max_docs", "limit", "re-index"]
        );
    }

    #[test]
    fn lines_and_paths_are_told_apart() {
        for l in ["  // a", "# a", "* a", "/** a", "<!-- a", "-- a"] {
            assert!(is_comment(l), "{l}");
        }
        for l in ["#[test]", "#define A 1", "#include <a.h>", "a // b", ""] {
            assert!(!is_comment(l), "{l}");
        }
        assert!(is_attribute("  @property") && is_attribute("#[inline]"));
        for l in [
            "pub(crate) const A: u8 = 1;",
            "  static B: u8 = 2;",
            "export default async function f() {",
            "func (d *DB) Open() {",
            "#define N 3",
        ] {
            assert!(is_declaration(l), "{l}");
        }
        assert!(!is_declaration("let a = fn_name();"));
        for p in [
            "a/tests/b.rs",
            "db_test.go",
            "src/x.test.ts",
            "test_a.py",
            "src/tests.rs",
        ] {
            assert!(is_test_path(p), "{p}");
        }
        assert!(!is_test_path("src/latest.rs") && !is_test_path("src/contest/a.rs"));
        assert!(is_doc_path("a/README.md") && is_data_path("a.JSON") && is_config_path("a.yml"));
    }
}
