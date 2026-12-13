//! Cross-source fuzzy identity resolution across platforms (#1799).
//!
//! Resolves whether records harvested from different platforms (GitHub,
//! YouTube, Reddit, X/Twitter, Mastodon, personal blogs, …) belong to the same
//! person or entity without requiring a shared exact primary key.
//!
//! ## Signals
//!
//! 1. **Bio cross-reference extraction** — platform URLs (`github.com/user`,
//!    `youtube.com/@chan`, `reddit.com/u/user`, `x.com/user`, …), labeled
//!    mentions (`GitHub: handle`), and non-attribution `@handle` mentions.
//! 2. **Canonicalized linked URL / domain match** — normalized personal site
//!    or profile URL match, with automatic organization-URL detection (a URL
//!    listed by multiple distinct accounts on the *same* platform is treated
//!    as a shared org/company site rather than a personal homepage).
//! 3. **Normalized handle similarity** — exact compact match, common
//!    platform affix stripping (`_dev`, `_yt`, `real_`, trailing digits),
//!    Jaro-Winkler, and Levenshtein similarity. Fuzzy handle similarity alone
//!    is capped below the default threshold so lookalikes do not false-merge.
//! 4. **Display-name token overlap** — Jaccard overlap over normalized name
//!    tokens, coupled with a full-name conflict penalty when two profiles
//!    carry full names that disagree (e.g. `"John Smith"` vs `"John Davis"`).
//!
//! ## Hub-node false-merge protection
//!
//! [`cluster_identities`] runs confidence-ordered agglomerative clustering
//! guarded by:
//! - maximum cluster size (`max_cluster_size`)
//! - maximum per-node accepted edge fan-out (`max_node_fanout`)
//! - same-platform collision refusal (one account per platform per cluster)
//! - all-pairs compatibility checking across candidate cluster merges

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// One profile record harvested from a source platform.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityProfile {
    /// Unique record identifier (e.g. `"github:alice_dev"`).
    pub id: String,
    /// Platform / source slug (e.g. `"github"`, `"youtube"`, `"reddit"`, `"twitter"`, `"x"`).
    #[serde(default, alias = "source")]
    pub platform: String,
    /// Platform handle / username (e.g. `"@alice_dev"`, `"u/alice_dev"`).
    #[serde(default, alias = "username", alias = "login", alias = "screen_name")]
    pub handle: String,
    /// Human-readable display name (e.g. `"Alice Chen"`).
    #[serde(default, alias = "name", alias = "full_name")]
    pub display_name: String,
    /// Profile bio / description text.
    #[serde(default, alias = "description", alias = "about")]
    pub bio: String,
    /// Explicit linked URLs on the profile.
    #[serde(default, alias = "links", alias = "websites")]
    pub urls: Vec<String>,
    /// Optional single URL field accepted alongside `urls`.
    #[serde(default, alias = "website", alias = "blog", alias = "homepage")]
    pub url: Option<String>,
    /// Optional free-text location.
    #[serde(default)]
    pub location: Option<String>,
}

/// Typed piece of evidence supporting a [`FuzzyIdentityEdge`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdentityEvidence {
    /// One profile's bio or URLs explicitly references the other's platform/handle.
    BioCrossRef {
        from_id: String,
        target_platform: Option<String>,
        target_handle: String,
        bidirectional: bool,
        score: f32,
    },
    /// Both profiles link to the same canonical URL or personal domain.
    UrlMatch {
        canonical_url: String,
        exact_path: bool,
        score: f32,
    },
    /// Normalized handle similarity between the two profiles.
    HandleSimilarity {
        left_normalized: String,
        right_normalized: String,
        match_type: String,
        jaro_winkler: f32,
        levenshtein_sim: f32,
        score: f32,
    },
    /// Display-name token overlap between the two profiles.
    DisplayNameOverlap {
        shared_tokens: Vec<String>,
        jaccard: f32,
        score: f32,
    },
}

/// A scored candidate identity match between two source records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FuzzyIdentityEdge {
    pub left_id: String,
    pub right_id: String,
    pub confidence: f32,
    pub evidence: Vec<IdentityEvidence>,
    pub matched_signals: Vec<String>,
}

/// Configuration for pairwise fuzzy identity matching.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzyMatchConfig {
    /// Minimum confidence in `[0.0, 1.0]` required to emit an edge (default `0.70`).
    pub threshold: f32,
    /// Whether to compare two records from the same non-empty platform (default `false`).
    pub allow_same_platform: bool,
}

impl Default for FuzzyMatchConfig {
    fn default() -> Self {
        Self {
            threshold: 0.70,
            allow_same_platform: false,
        }
    }
}

/// Configuration for hub-safe transitive clustering over fuzzy identity edges.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzyClusterConfig {
    /// Maximum number of profiles allowed in a single merged cluster (default `8`).
    pub max_cluster_size: usize,
    /// Maximum accepted edges incident to any single profile node (default `6`).
    pub max_node_fanout: usize,
    /// Allow two profiles from the same platform inside one cluster (default `false`).
    pub allow_same_platform_in_cluster: bool,
    /// Require all cross-pairs in a proposed merge to be attribute-compatible (default `true`).
    pub enforce_pairwise_compatibility: bool,
}

impl Default for FuzzyClusterConfig {
    fn default() -> Self {
        Self {
            max_cluster_size: 8,
            max_node_fanout: 6,
            allow_same_platform_in_cluster: false,
            enforce_pairwise_compatibility: true,
        }
    }
}

/// One resolved identity cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FuzzyCluster {
    pub cluster_id: usize,
    pub member_ids: Vec<String>,
    pub avg_edge_confidence: f32,
}

/// A candidate edge refused by the cluster guard (for diagnostics/auditing).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockedMerge {
    pub left_id: String,
    pub right_id: String,
    pub confidence: f32,
    pub reason: String,
}

/// Full output of guarded transitive identity clustering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FuzzyClusterResult {
    pub clusters: Vec<FuzzyCluster>,
    pub accepted_edges: Vec<FuzzyIdentityEdge>,
    pub blocked_merges: Vec<BlockedMerge>,
}

/// Canonicalized representation of a linked URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CanonicalUrl {
    /// Full canonical key: `host` or `host/path` (lowercase, no scheme/www/query/fragment).
    pub full: String,
    /// Lowercase host without `www.`.
    pub host: String,
    /// Normalized path without leading/trailing `/`.
    pub path: String,
    /// True when `host` is a shared multi-tenant platform (GitHub, YouTube, etc.).
    pub multi_tenant: bool,
}

/// A cross-reference extracted from a profile's bio or linked URLs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CrossRef {
    /// Normalized target platform (`"github"`, `"youtube"`, `"twitter"`, `"reddit"`, …),
    /// or `None` for an untyped `@handle` mention.
    pub platform: Option<String>,
    /// Compact normalized target handle.
    pub handle_compact: String,
    /// Raw extracted handle for human-readable evidence.
    pub raw_handle: String,
}

// ── Normalization & string similarity ────────────────────────────────────────

/// Canonicalize a platform name (`"x"`, `"x.com"`, `"twitter.com"` → `"twitter"`, etc.).
pub fn normalize_platform(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    let s = s.strip_prefix("www.").unwrap_or(&s);
    match s {
        "x" | "x.com" | "twitter" | "twitter.com" => "twitter".to_string(),
        "github" | "github.com" | "gh" => "github".to_string(),
        "youtube" | "youtube.com" | "youtu.be" | "yt" => "youtube".to_string(),
        "reddit" | "reddit.com" => "reddit".to_string(),
        "gitlab" | "gitlab.com" => "gitlab".to_string(),
        "linkedin" | "linkedin.com" => "linkedin".to_string(),
        "twitch" | "twitch.tv" => "twitch".to_string(),
        "instagram" | "instagram.com" | "ig" => "instagram".to_string(),
        "bluesky" | "bsky" | "bsky.app" => "bluesky".to_string(),
        "mastodon" | "mastodon.social" | "fosstodon.org" | "hachyderm.io" => "mastodon".to_string(),
        other => other.to_string(),
    }
}

/// Normalize a handle by stripping platform prefixes (`@`, `u/`, `/u/`),
/// lowercasing, and removing separator punctuation (`_`, `-`, `.`).
pub fn normalize_handle(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    loop {
        if let Some(rest) = s.strip_prefix('@') {
            s = rest.to_string();
        } else if let Some(rest) = s.strip_prefix("/u/") {
            s = rest.to_string();
        } else if let Some(rest) = s.strip_prefix("u/") {
            s = rest.to_string();
        } else {
            break;
        }
    }
    // Strip Mastodon instance suffix (`user@instance.tld` -> `user`).
    if let Some((local, _)) = s.split_once('@') {
        if !local.is_empty() {
            s = local.to_string();
        }
    }
    s.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// Strip common platform/persona prefixes, suffixes, and trailing digits from
/// a compact normalized handle when a distinctive core (>= 4 chars) remains.
pub fn strip_handle_affixes(compact: &str) -> String {
    const PREFIXES: &[&str] = &[
        "official", "thereal", "real", "the", "its", "im", "mr", "ms", "dr",
    ];
    const SUFFIXES: &[&str] = &[
        "official", "channel", "studio", "gaming", "coding", "media", "plays", "codes", "labs",
        "tech", "blog", "news", "live", "code", "dev", "eng", "ops", "sec", "hq", "tv", "yt", "io",
        "rs", "py", "js", "ai", "ml", "gg", "x",
    ];

    let mut cur = compact.to_string();
    // Trim trailing digits if a meaningful alphabetic core remains.
    let without_digits = cur.trim_end_matches(|c: char| c.is_ascii_digit());
    if without_digits.len() >= 4 && without_digits.chars().any(|c| c.is_ascii_alphabetic()) {
        cur = without_digits.to_string();
    }
    for p in PREFIXES {
        if let Some(rest) = cur.strip_prefix(p) {
            if rest.len() >= 4 {
                cur = rest.to_string();
                break;
            }
        }
    }
    for s in SUFFIXES {
        if let Some(rest) = cur.strip_suffix(s) {
            if rest.len() >= 4 {
                cur = rest.to_string();
                break;
            }
        }
    }
    let without_digits = cur.trim_end_matches(|c: char| c.is_ascii_digit());
    if without_digits.len() >= 4 && without_digits.chars().any(|c| c.is_ascii_alphabetic()) {
        cur = without_digits.to_string();
    }
    cur
}

/// Standard Jaro-Winkler string similarity in `[0.0, 1.0]`.
pub fn jaro_winkler(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let match_dist = (a.len().max(b.len()) / 2).saturating_sub(1);
    let mut a_matched = vec![false; a.len()];
    let mut b_matched = vec![false; b.len()];
    let mut matches = 0usize;

    for (i, &ac) in a.iter().enumerate() {
        let start = i.saturating_sub(match_dist);
        let end = (i + match_dist + 1).min(b.len());
        for j in start..end {
            if !b_matched[j] && b[j] == ac {
                a_matched[i] = true;
                b_matched[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }

    let mut transpositions = 0usize;
    let mut k = 0usize;
    for i in 0..a.len() {
        if !a_matched[i] {
            continue;
        }
        while !b_matched[k] {
            k += 1;
        }
        if a[i] != b[k] {
            transpositions += 1;
        }
        k += 1;
    }

    let m = matches as f32;
    let jaro =
        (m / a.len() as f32 + m / b.len() as f32 + (m - (transpositions as f32) / 2.0) / m) / 3.0;
    let prefix = a
        .iter()
        .zip(b.iter())
        .take(4)
        .take_while(|(x, y)| x == y)
        .count() as f32;
    (jaro + prefix * 0.1 * (1.0 - jaro)).min(1.0)
}

/// Normalized Levenshtein similarity `1.0 - dist / max(len(a), len(b))` in `[0.0, 1.0]`.
pub fn levenshtein_similarity(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[b.len()];
    1.0 - (dist as f32 / max_len as f32)
}

fn is_multi_tenant_host(host: &str) -> bool {
    const MULTI_TENANT: &[&str] = &[
        "github.com",
        "gitlab.com",
        "bitbucket.org",
        "youtube.com",
        "youtu.be",
        "twitter.com",
        "x.com",
        "reddit.com",
        "old.reddit.com",
        "linkedin.com",
        "medium.com",
        "substack.com",
        "dev.to",
        "linktr.ee",
        "twitch.tv",
        "instagram.com",
        "facebook.com",
        "tiktok.com",
        "discord.gg",
        "discord.com",
        "t.me",
        "bit.ly",
        "tinyurl.com",
        "wordpress.com",
        "blogspot.com",
        "notion.so",
        "patreon.com",
        "ko-fi.com",
        "buymeacoffee.com",
        "bsky.app",
        "mastodon.social",
        "fosstodon.org",
        "hachyderm.io",
        "npmjs.com",
        "crates.io",
        "pypi.org",
        "kaggle.com",
        "huggingface.co",
        "stackoverflow.com",
        "news.ycombinator.com",
        "gist.github.com",
    ];
    MULTI_TENANT.contains(&host)
}

/// Canonicalize a URL string into host + path without scheme, `www.`, query or fragment.
pub fn canonicalize_url(raw: &str) -> Option<CanonicalUrl> {
    let trimmed = raw.trim().trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '"' | '\''
        )
    });
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let without_frag = without_scheme.split('#').next().unwrap_or(without_scheme);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let (raw_host, raw_path) = match without_query.split_once('/') {
        Some((h, p)) => (h, p),
        None => (without_query, ""),
    };
    // Strip optional userinfo and port.
    let host_no_user = raw_host.rsplit('@').next().unwrap_or(raw_host);
    let host_no_port = host_no_user.split(':').next().unwrap_or(host_no_user);
    let host_lower = host_no_port.to_ascii_lowercase();
    let host = host_lower
        .strip_prefix("www.")
        .unwrap_or(&host_lower)
        .to_string();
    if !host.contains('.') || host.starts_with('.') || host.ends_with('.') || host.len() < 4 {
        return None;
    }
    let path = raw_path
        .trim_matches('/')
        .trim_end_matches(|c: char| matches!(c, '.' | ',' | ')' | ']'))
        .to_ascii_lowercase();
    let multi_tenant = is_multi_tenant_host(&host);
    // A bare multi-tenant root (e.g. `https://github.com`) carries no identity signal.
    if multi_tenant && path.is_empty() {
        return None;
    }
    let full = if path.is_empty() {
        host.clone()
    } else {
        format!("{host}/{path}")
    };
    Some(CanonicalUrl {
        full,
        host,
        path,
        multi_tenant,
    })
}

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)\b(?:https?://)?(?:www\.)?(?:[a-z0-9-]+\.)+[a-z]{2,}(?:/[^\s"'<>)\]]*)?"#)
            .expect("valid url regex")
    })
}

fn labeled_ref_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(github|gh|youtube|yt|twitter|x|reddit|gitlab|twitch|bluesky|bsky)\s*(?::|->|=>|=|\|)\s*(?:u/|/u/)?@?([a-z0-9][a-z0-9_.-]{1,38})",
        )
        .expect("valid labeled ref regex")
    })
}

fn reddit_u_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s(\[,;|/])u/([a-z0-9][a-z0-9_-]{1,38})").expect("valid u/ regex")
    })
}

fn at_mention_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(^|[^a-z0-9._%+-])@([a-z0-9][a-z0-9_.-]{2,38})").expect("valid @ regex")
    })
}

fn is_reserved_platform_segment(platform: &str, seg: &str) -> bool {
    match platform {
        "github" => matches!(
            seg,
            "orgs"
                | "topics"
                | "features"
                | "sponsors"
                | "about"
                | "settings"
                | "marketplace"
                | "explore"
                | "search"
                | "issues"
                | "pulls"
                | "login"
                | "join"
                | "trending"
                | "pricing"
                | "enterprise"
                | "security"
        ),
        "twitter" => matches!(
            seg,
            "home"
                | "explore"
                | "search"
                | "intent"
                | "i"
                | "share"
                | "status"
                | "hashtag"
                | "settings"
                | "notifications"
                | "messages"
        ),
        "youtube" => matches!(seg, "watch" | "shorts" | "playlist" | "results" | "feed"),
        "reddit" => matches!(seg, "r" | "comments" | "submit" | "wiki" | "prefs"),
        _ => false,
    }
}

fn cross_ref_from_url(url: &CanonicalUrl) -> Option<CrossRef> {
    let segs: Vec<&str> = url.path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    let (platform, raw_handle) = match url.host.as_str() {
        "github.com" => ("github", segs[0]),
        "gitlab.com" => ("gitlab", segs[0]),
        "twitter.com" | "x.com" => ("twitter", segs[0]),
        "twitch.tv" => ("twitch", segs[0]),
        "instagram.com" => ("instagram", segs[0]),
        "youtube.com" => {
            if let Some(h) = segs[0].strip_prefix('@') {
                ("youtube", h)
            } else if matches!(segs[0], "c" | "user" | "channel") && segs.len() >= 2 {
                ("youtube", segs[1])
            } else {
                return None;
            }
        }
        "reddit.com" | "old.reddit.com" => {
            if matches!(segs[0], "u" | "user") && segs.len() >= 2 {
                ("reddit", segs[1])
            } else {
                return None;
            }
        }
        "linkedin.com" => {
            if segs[0] == "in" && segs.len() >= 2 {
                ("linkedin", segs[1])
            } else {
                return None;
            }
        }
        "bsky.app" => {
            if segs[0] == "profile" && segs.len() >= 2 {
                let h = segs[1].strip_suffix(".bsky.social").unwrap_or(segs[1]);
                ("bluesky", h)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    if is_reserved_platform_segment(platform, raw_handle) {
        return None;
    }
    let compact = normalize_handle(raw_handle);
    if compact.len() < 2 {
        return None;
    }
    Some(CrossRef {
        platform: Some(platform.to_string()),
        handle_compact: compact,
        raw_handle: raw_handle.to_string(),
    })
}

fn is_attribution_mention_prefix(prefix: &str) -> bool {
    let lower = prefix.trim_end().to_ascii_lowercase();
    const ATTR_WORDS: &[&str] = &[
        "at",
        "for",
        "with",
        "from",
        "by",
        "to",
        "of",
        "via",
        "cc",
        "team",
        "org",
        "former",
        "ex",
        "prev",
        "previously",
        "maintainer",
        "contributor",
        "building",
        "working",
        "engineer",
        "developer",
        "founder",
        "host",
        "co-host",
    ];
    lower
        .split_whitespace()
        .last()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
        .is_some_and(|w| ATTR_WORDS.contains(&w))
}

/// Extract platform cross-references from a profile's bio text and linked URLs.
pub fn extract_bio_cross_refs(bio: &str, urls: &[String]) -> Vec<CrossRef> {
    let mut out: Vec<CrossRef> = Vec::new();
    let mut seen: HashSet<(Option<String>, String)> = HashSet::new();
    let mut push = |cr: CrossRef| {
        if seen.insert((cr.platform.clone(), cr.handle_compact.clone())) {
            out.push(cr);
        }
    };

    // 1. Explicit URLs list + URLs embedded in bio text.
    for u in urls {
        if let Some(cu) = canonicalize_url(u) {
            if let Some(cr) = cross_ref_from_url(&cu) {
                push(cr);
            }
        }
    }
    for m in url_regex().find_iter(bio) {
        if let Some(cu) = canonicalize_url(m.as_str()) {
            if let Some(cr) = cross_ref_from_url(&cu) {
                push(cr);
            }
        }
    }

    // 2. Labeled platform mentions (`GitHub: handle`, `YT: @chan`, `X: @handle`).
    for caps in labeled_ref_regex().captures_iter(bio) {
        let plat = normalize_platform(&caps[1]);
        let raw = caps[2].trim_end_matches('.');
        let compact = normalize_handle(raw);
        if compact.len() >= 2 && !is_reserved_platform_segment(&plat, raw) {
            push(CrossRef {
                platform: Some(plat),
                handle_compact: compact,
                raw_handle: raw.to_string(),
            });
        }
    }

    // 3. Inline Reddit `u/handle`.
    for caps in reddit_u_regex().captures_iter(bio) {
        let raw = caps[1].trim_end_matches('.');
        let compact = normalize_handle(raw);
        if compact.len() >= 2 {
            push(CrossRef {
                platform: Some("reddit".to_string()),
                handle_compact: compact,
                raw_handle: raw.to_string(),
            });
        }
    }

    // 4. Bare `@handle` mentions (excluding emails, youtube.com/@foo already
    //    parsed above, and employer/org attributions like "engineer at @acme").
    for caps in at_mention_regex().captures_iter(bio) {
        let full_match = caps.get(0).unwrap();
        let before = &bio[..full_match.start()];
        if before.ends_with("youtube.com/") || before.ends_with("medium.com/") {
            continue;
        }
        if is_attribution_mention_prefix(before) {
            continue;
        }
        let raw = caps[2].trim_end_matches('.');
        let compact = normalize_handle(raw);
        if compact.len() >= 3 {
            push(CrossRef {
                platform: None,
                handle_compact: compact,
                raw_handle: raw.to_string(),
            });
        }
    }

    out
}

fn normalize_name_tokens(display_name: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "dr", "mr", "ms", "mrs", "prof", "jr", "sr", "phd", "md", "dev", "official", "channel",
        "the", "and", "of", "inc", "llc", "labs", "tv", "yt", "hd", "hq",
    ];
    let mut out = Vec::new();
    for raw in display_name.split(|c: char| !c.is_alphanumeric()) {
        let tok = raw.to_ascii_lowercase();
        if tok.len() < 2 || STOP.contains(&tok.as_str()) {
            continue;
        }
        if !out.contains(&tok) {
            out.push(tok);
        }
    }
    out
}

fn is_generic_handle(compact: &str) -> bool {
    const GENERIC: &[&str] = &[
        "admin", "user", "test", "guest", "root", "owner", "hello", "contact", "info", "support",
        "alex", "john", "jane", "mike", "dave", "chris", "sarah", "david", "james", "mary",
        "daniel", "emily", "michael", "robert", "music", "video", "coding", "gaming", "rust",
        "python", "linux",
    ];
    GENERIC.contains(&compact)
}

// ── Precomputed profile representation ───────────────────────────────────────

struct PreparedProfile<'a> {
    raw: &'a IdentityProfile,
    platform: String,
    handle_compact: String,
    handle_core: String,
    name_tokens: Vec<String>,
    urls: Vec<CanonicalUrl>,
    cross_refs: Vec<CrossRef>,
}

impl<'a> PreparedProfile<'a> {
    fn from_profile(raw: &'a IdentityProfile) -> Self {
        let platform = normalize_platform(&raw.platform);
        let handle_compact = normalize_handle(&raw.handle);
        let handle_core = strip_handle_affixes(&handle_compact);
        let name_tokens = normalize_name_tokens(&raw.display_name);

        let mut all_raw_urls: Vec<String> = raw.urls.clone();
        if let Some(u) = &raw.url {
            if !u.trim().is_empty() {
                all_raw_urls.push(u.clone());
            }
        }
        let cross_refs = extract_bio_cross_refs(&raw.bio, &all_raw_urls);

        let mut urls: Vec<CanonicalUrl> = Vec::new();
        let mut seen_urls: HashSet<String> = HashSet::new();
        let mut push_url = |s: &str| {
            if let Some(cu) = canonicalize_url(s) {
                if seen_urls.insert(cu.full.clone()) {
                    urls.push(cu);
                }
            }
        };
        for u in &all_raw_urls {
            push_url(u);
        }
        for m in url_regex().find_iter(&raw.bio) {
            push_url(m.as_str());
        }

        Self {
            raw,
            platform,
            handle_compact,
            handle_core,
            name_tokens,
            urls,
            cross_refs,
        }
    }
}

struct UrlCorpusStats {
    /// For each canonical full URL: how many profiles list it, and max count on any single platform.
    full_counts: HashMap<String, usize>,
    full_same_platform_max: HashMap<String, usize>,
    /// For each personal (non-multi-tenant) domain: total count and max count on any single platform.
    domain_counts: HashMap<String, usize>,
    domain_same_platform_max: HashMap<String, usize>,
}

impl UrlCorpusStats {
    fn build(profiles: &[PreparedProfile<'_>]) -> Self {
        let mut full_counts: HashMap<String, usize> = HashMap::new();
        let mut full_per_plat: HashMap<(String, String), usize> = HashMap::new();
        let mut domain_counts: HashMap<String, usize> = HashMap::new();
        let mut domain_per_plat: HashMap<(String, String), usize> = HashMap::new();

        for p in profiles {
            let mut seen_full = HashSet::new();
            let mut seen_dom = HashSet::new();
            for u in &p.urls {
                if seen_full.insert(u.full.clone()) {
                    *full_counts.entry(u.full.clone()).or_insert(0) += 1;
                    if !p.platform.is_empty() {
                        *full_per_plat
                            .entry((u.full.clone(), p.platform.clone()))
                            .or_insert(0) += 1;
                    }
                }
                if !u.multi_tenant && seen_dom.insert(u.host.clone()) {
                    *domain_counts.entry(u.host.clone()).or_insert(0) += 1;
                    if !p.platform.is_empty() {
                        *domain_per_plat
                            .entry((u.host.clone(), p.platform.clone()))
                            .or_insert(0) += 1;
                    }
                }
            }
        }

        let mut full_same_platform_max: HashMap<String, usize> = HashMap::new();
        for ((url, _), cnt) in full_per_plat {
            let e = full_same_platform_max.entry(url).or_insert(0);
            if cnt > *e {
                *e = cnt;
            }
        }
        let mut domain_same_platform_max: HashMap<String, usize> = HashMap::new();
        for ((dom, _), cnt) in domain_per_plat {
            let e = domain_same_platform_max.entry(dom).or_insert(0);
            if cnt > *e {
                *e = cnt;
            }
        }

        Self {
            full_counts,
            full_same_platform_max,
            domain_counts,
            domain_same_platform_max,
        }
    }

    fn is_shared_org_url(&self, full: &str) -> bool {
        self.full_same_platform_max.get(full).copied().unwrap_or(0) >= 2
            || self.full_counts.get(full).copied().unwrap_or(0) > 6
    }

    fn is_shared_org_domain(&self, host: &str) -> bool {
        self.domain_same_platform_max
            .get(host)
            .copied()
            .unwrap_or(0)
            >= 2
            || self.domain_counts.get(host).copied().unwrap_or(0) > 6
    }
}

// ── Pairwise scoring ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameConflict {
    None,
    /// Both have >= 2 tokens and share 1 token (e.g. `"John Smith"` vs `"John Davis"`).
    Partial,
    /// Both have >= 2 tokens and share 0 tokens (e.g. `"Alice Chen"` vs `"Bob Martinez"`).
    Complete,
}

fn check_name_conflict(a: &[String], b: &[String]) -> NameConflict {
    if a.len() < 2 || b.len() < 2 {
        return NameConflict::None;
    }
    let shared = a.iter().filter(|t| b.contains(t)).count();
    if shared == 0 {
        NameConflict::Complete
    } else if shared == 1 {
        NameConflict::Partial
    } else {
        NameConflict::None
    }
}

fn ref_matches_profile(cr: &CrossRef, target: &PreparedProfile<'_>) -> Option<bool> {
    if target.handle_compact.is_empty() {
        return None;
    }
    if cr.handle_compact != target.handle_compact {
        return None;
    }
    match &cr.platform {
        Some(p) if !target.platform.is_empty() => {
            if p == &target.platform {
                Some(true) // platform-specific match
            } else {
                None
            }
        }
        Some(_) => Some(true),
        None => Some(false), // untyped @handle match
    }
}

fn score_pair(
    left: &PreparedProfile<'_>,
    right: &PreparedProfile<'_>,
    url_stats: &UrlCorpusStats,
) -> Option<FuzzyIdentityEdge> {
    let mut evidence: Vec<IdentityEvidence> = Vec::new();
    let mut signals: Vec<String> = Vec::new();

    // 1. Bio cross-reference signal
    let left_to_right = left
        .cross_refs
        .iter()
        .filter_map(|cr| ref_matches_profile(cr, right).map(|typed| (cr, typed)))
        .max_by_key(|(_, typed)| *typed);
    let right_to_left = right
        .cross_refs
        .iter()
        .filter_map(|cr| ref_matches_profile(cr, left).map(|typed| (cr, typed)))
        .max_by_key(|(_, typed)| *typed);

    let mut s_xref = 0.0f32;
    let mut has_strong_proof = false;
    match (left_to_right, right_to_left) {
        (Some((cr, lt)), Some((_, rt))) => {
            let typed = lt || rt;
            s_xref = if typed { 0.98 } else { 0.84 };
            has_strong_proof = true;
            evidence.push(IdentityEvidence::BioCrossRef {
                from_id: left.raw.id.clone(),
                target_platform: cr.platform.clone(),
                target_handle: cr.raw_handle.clone(),
                bidirectional: true,
                score: s_xref,
            });
            signals.push("bio_cross_ref".to_string());
        }
        (Some((cr, typed)), None) => {
            s_xref = if typed { 0.88 } else { 0.48 };
            if typed {
                has_strong_proof = true;
            }
            evidence.push(IdentityEvidence::BioCrossRef {
                from_id: left.raw.id.clone(),
                target_platform: cr.platform.clone(),
                target_handle: cr.raw_handle.clone(),
                bidirectional: false,
                score: s_xref,
            });
            signals.push("bio_cross_ref".to_string());
        }
        (None, Some((cr, typed))) => {
            s_xref = if typed { 0.88 } else { 0.48 };
            if typed {
                has_strong_proof = true;
            }
            evidence.push(IdentityEvidence::BioCrossRef {
                from_id: right.raw.id.clone(),
                target_platform: cr.platform.clone(),
                target_handle: cr.raw_handle.clone(),
                bidirectional: false,
                score: s_xref,
            });
            signals.push("bio_cross_ref".to_string());
        }
        (None, None) => {}
    }

    // 2. Canonicalized URL / personal domain match
    let mut s_url = 0.0f32;
    let mut best_url_ev: Option<IdentityEvidence> = None;
    for lu in &left.urls {
        for ru in &right.urls {
            if lu.full == ru.full {
                let shared_org = url_stats.is_shared_org_url(&lu.full);
                let sc = if shared_org { 0.15 } else { 0.90 };
                if sc > s_url {
                    s_url = sc;
                    if !shared_org {
                        has_strong_proof = true;
                    }
                    best_url_ev = Some(IdentityEvidence::UrlMatch {
                        canonical_url: lu.full.clone(),
                        exact_path: true,
                        score: sc,
                    });
                }
            } else if !lu.multi_tenant && !ru.multi_tenant && lu.host == ru.host {
                let shared_org = url_stats.is_shared_org_domain(&lu.host);
                let sc = if shared_org { 0.12 } else { 0.80 };
                if sc > s_url {
                    s_url = sc;
                    if !shared_org {
                        has_strong_proof = true;
                    }
                    best_url_ev = Some(IdentityEvidence::UrlMatch {
                        canonical_url: lu.host.clone(),
                        exact_path: false,
                        score: sc,
                    });
                }
            }
        }
    }
    if let Some(ev) = best_url_ev {
        evidence.push(ev);
        signals.push("url_match".to_string());
    }

    // 3. Normalized handle similarity
    let mut s_handle = 0.0f32;
    if !left.handle_compact.is_empty() && !right.handle_compact.is_empty() {
        let jw = jaro_winkler(&left.handle_compact, &right.handle_compact);
        let lev = levenshtein_similarity(&left.handle_compact, &right.handle_compact);
        let min_len = left.handle_compact.len().min(right.handle_compact.len());

        let (match_type, score) = if left.handle_compact == right.handle_compact {
            let sc = if is_generic_handle(&left.handle_compact) || min_len <= 3 {
                0.20
            } else if min_len >= 8 {
                0.74
            } else if min_len >= 5 {
                0.62
            } else {
                0.35
            };
            ("exact", sc)
        } else if !left.handle_core.is_empty()
            && left.handle_core == right.handle_core
            && left.handle_core.len() >= 4
        {
            let sc = if is_generic_handle(&left.handle_core) {
                0.20
            } else if left.handle_core.len() >= 7 {
                0.58
            } else if left.handle_core.len() >= 5 {
                0.48
            } else {
                0.30
            };
            ("affix_stripped", sc)
        } else {
            let core_jw = jaro_winkler(&left.handle_core, &right.handle_core);
            let core_lev = levenshtein_similarity(&left.handle_core, &right.handle_core);
            let best_jw = jw.max(core_jw);
            let best_lev = lev.max(core_lev);
            if min_len >= 5 && best_jw >= 0.85 && best_lev >= 0.65 {
                let kind = if best_jw >= best_lev {
                    "jaro_winkler"
                } else {
                    "levenshtein"
                };
                // Capped strictly below 0.70 so fuzzy handle similarity alone
                // never merges lookalike handles without corroborating evidence.
                let sc = (0.44 * (0.5 * best_jw + 0.5 * best_lev)).min(0.45);
                (kind, sc)
            } else {
                ("", 0.0)
            }
        };

        if score > 0.0 {
            s_handle = score;
            evidence.push(IdentityEvidence::HandleSimilarity {
                left_normalized: left.handle_compact.clone(),
                right_normalized: right.handle_compact.clone(),
                match_type: match_type.to_string(),
                jaro_winkler: jw,
                levenshtein_sim: lev,
                score,
            });
            signals.push(format!("handle_{match_type}"));
        }
    }

    // 4. Display-name token overlap & conflict check
    let mut s_name = 0.0f32;
    let name_conflict = check_name_conflict(&left.name_tokens, &right.name_tokens);
    if !left.name_tokens.is_empty() && !right.name_tokens.is_empty() {
        let shared: Vec<String> = left
            .name_tokens
            .iter()
            .filter(|t| right.name_tokens.contains(t))
            .cloned()
            .collect();
        let union_len = left.name_tokens.len() + right.name_tokens.len() - shared.len();
        let jaccard = if union_len == 0 {
            0.0
        } else {
            shared.len() as f32 / union_len as f32
        };

        if shared.len() >= 2 {
            // Full-name match (e.g. "Alice Chen" == "Alice Chen"): strong
            // corroboration (up to 0.50), still below 0.70 on its own so
            // unrelated people who share a common name do not false-merge.
            s_name = (0.50 * jaccard).min(0.50);
            evidence.push(IdentityEvidence::DisplayNameOverlap {
                shared_tokens: shared,
                jaccard,
                score: s_name,
            });
            signals.push("display_name_overlap".to_string());
        } else if shared.len() == 1 && name_conflict == NameConflict::None {
            // One profile has only a single name token (e.g. "Linus" vs "Linus Torvalds").
            s_name = (0.20 * jaccard).max(0.14);
            evidence.push(IdentityEvidence::DisplayNameOverlap {
                shared_tokens: shared,
                jaccard,
                score: s_name,
            });
            signals.push("display_name_partial".to_string());
        }
    }

    if evidence.is_empty() {
        return None;
    }

    // Combine positive signals via noisy-OR.
    let mut confidence = 1.0 - (1.0 - s_xref) * (1.0 - s_url) * (1.0 - s_handle) * (1.0 - s_name);

    // Apply full-name conflict penalty unless overridden by verified strong
    // proof (direct platform bio cross-ref or unique personal URL).
    if !has_strong_proof {
        match name_conflict {
            NameConflict::Partial => confidence = (confidence - 0.28).max(0.0),
            NameConflict::Complete => confidence = (confidence - 0.35).max(0.0),
            NameConflict::None => {}
        }
    }

    confidence = confidence.clamp(0.0, 1.0);
    Some(FuzzyIdentityEdge {
        left_id: left.raw.id.clone(),
        right_id: right.raw.id.clone(),
        confidence,
        evidence,
        matched_signals: signals,
    })
}

/// Compute all fuzzy cross-source identity edges meeting `config.threshold`.
///
/// Output is deterministically ordered by descending confidence, then
/// `(left_id, right_id)` ascending.
pub fn match_profiles(
    profiles: &[IdentityProfile],
    config: &FuzzyMatchConfig,
) -> Vec<FuzzyIdentityEdge> {
    let prepared: Vec<PreparedProfile<'_>> =
        profiles.iter().map(PreparedProfile::from_profile).collect();
    let url_stats = UrlCorpusStats::build(&prepared);

    let mut edges = Vec::new();
    for i in 0..prepared.len() {
        for j in (i + 1)..prepared.len() {
            let a = &prepared[i];
            let b = &prepared[j];
            if !config.allow_same_platform
                && !a.platform.is_empty()
                && !b.platform.is_empty()
                && a.platform == b.platform
            {
                continue;
            }
            // Canonicalize left/right order by id so output is stable.
            let (left, right) = if a.raw.id <= b.raw.id { (a, b) } else { (b, a) };
            if let Some(edge) = score_pair(left, right, &url_stats) {
                if edge.confidence >= config.threshold {
                    edges.push(edge);
                }
            }
        }
    }

    edges.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.left_id.cmp(&b.left_id))
            .then_with(|| a.right_id.cmp(&b.right_id))
    });
    edges
}

// ── Guarded transitive clustering (hub-node false-merge protection) ──────────

fn edge_has_strong_proof(edge: &FuzzyIdentityEdge) -> bool {
    edge.evidence.iter().any(|ev| match ev {
        IdentityEvidence::BioCrossRef {
            target_platform,
            bidirectional,
            ..
        } => target_platform.is_some() || *bidirectional,
        IdentityEvidence::UrlMatch { score, .. } => *score >= 0.75,
        _ => false,
    })
}

/// Run guarded transitive clustering over candidate edges.
///
/// Prevents hub-node false merges via:
/// 1. `max_cluster_size` — caps total members in any cluster.
/// 2. `max_node_fanout` — caps accepted edges incident to any single node.
/// 3. `allow_same_platform_in_cluster` — prevents bridging two distinct accounts
///    on the same platform into one identity cluster.
/// 4. `enforce_pairwise_compatibility` — refuses merges where any cross-cluster
///    pair has conflicting full display names without direct verified proof.
pub fn cluster_identities(
    profiles: &[IdentityProfile],
    edges: &[FuzzyIdentityEdge],
    config: &FuzzyClusterConfig,
) -> FuzzyClusterResult {
    let prepared: Vec<PreparedProfile<'_>> =
        profiles.iter().map(PreparedProfile::from_profile).collect();
    let idx_by_id: HashMap<&str, usize> = prepared
        .iter()
        .enumerate()
        .map(|(i, p)| (p.raw.id.as_str(), i))
        .collect();

    // Lookup for direct strong-proof edges between pairs.
    let mut strong_pairs: HashSet<(usize, usize)> = HashSet::new();
    for e in edges {
        if let (Some(&u), Some(&v)) = (
            idx_by_id.get(e.left_id.as_str()),
            idx_by_id.get(e.right_id.as_str()),
        ) {
            if edge_has_strong_proof(e) {
                let pair = if u < v { (u, v) } else { (v, u) };
                strong_pairs.insert(pair);
            }
        }
    }

    let mut sorted_edges = edges.to_vec();
    sorted_edges.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.left_id.cmp(&b.left_id))
            .then_with(|| a.right_id.cmp(&b.right_id))
    });

    // Cluster membership tracked explicitly (each index starts in its own singleton cluster).
    let mut cluster_of: Vec<usize> = (0..prepared.len()).collect();
    let mut members: Vec<Vec<usize>> = (0..prepared.len()).map(|i| vec![i]).collect();
    let mut cluster_edge_confs: Vec<Vec<f32>> = vec![Vec::new(); prepared.len()];
    let mut node_degree: Vec<usize> = vec![0; prepared.len()];

    let mut accepted_edges = Vec::new();
    let mut blocked_merges = Vec::new();

    for edge in sorted_edges {
        let (Some(&u), Some(&v)) = (
            idx_by_id.get(edge.left_id.as_str()),
            idx_by_id.get(edge.right_id.as_str()),
        ) else {
            continue;
        };
        if u == v {
            continue;
        }
        let cu = cluster_of[u];
        let cv = cluster_of[v];
        if cu == cv {
            cluster_edge_confs[cu].push(edge.confidence);
            accepted_edges.push(edge);
            continue;
        }

        // Guard 1: per-node fan-out limit.
        if node_degree[u] >= config.max_node_fanout || node_degree[v] >= config.max_node_fanout {
            blocked_merges.push(BlockedMerge {
                left_id: edge.left_id,
                right_id: edge.right_id,
                confidence: edge.confidence,
                reason: "max_node_fanout".to_string(),
            });
            continue;
        }

        // Guard 2: max cluster size limit.
        if members[cu].len() + members[cv].len() > config.max_cluster_size {
            blocked_merges.push(BlockedMerge {
                left_id: edge.left_id,
                right_id: edge.right_id,
                confidence: edge.confidence,
                reason: "max_cluster_size".to_string(),
            });
            continue;
        }

        // Guard 3: same-platform collision check across clusters.
        if !config.allow_same_platform_in_cluster {
            let mut same_plat = false;
            for &a in &members[cu] {
                if prepared[a].platform.is_empty() {
                    continue;
                }
                for &b in &members[cv] {
                    if !prepared[b].platform.is_empty()
                        && prepared[a].platform == prepared[b].platform
                    {
                        same_plat = true;
                        break;
                    }
                }
                if same_plat {
                    break;
                }
            }
            if same_plat {
                blocked_merges.push(BlockedMerge {
                    left_id: edge.left_id,
                    right_id: edge.right_id,
                    confidence: edge.confidence,
                    reason: "same_platform_collision".to_string(),
                });
                continue;
            }
        }

        // Guard 4: all-pairs compatibility check across clusters.
        if config.enforce_pairwise_compatibility {
            let mut incompatible = false;
            for &a in &members[cu] {
                for &b in &members[cv] {
                    let pair = if a < b { (a, b) } else { (b, a) };
                    if strong_pairs.contains(&pair) {
                        continue;
                    }
                    if check_name_conflict(&prepared[a].name_tokens, &prepared[b].name_tokens)
                        != NameConflict::None
                    {
                        incompatible = true;
                        break;
                    }
                }
                if incompatible {
                    break;
                }
            }
            if incompatible {
                blocked_merges.push(BlockedMerge {
                    left_id: edge.left_id,
                    right_id: edge.right_id,
                    confidence: edge.confidence,
                    reason: "pairwise_incompatible".to_string(),
                });
                continue;
            }
        }

        // All guards passed — merge cv into cu (keeping smaller cluster id as root).
        let (dst, src) = if cu < cv { (cu, cv) } else { (cv, cu) };
        let moved = std::mem::take(&mut members[src]);
        for m in moved {
            cluster_of[m] = dst;
            members[dst].push(m);
        }
        let moved_confs = std::mem::take(&mut cluster_edge_confs[src]);
        cluster_edge_confs[dst].extend(moved_confs);
        cluster_edge_confs[dst].push(edge.confidence);
        node_degree[u] += 1;
        node_degree[v] += 1;
        accepted_edges.push(edge);
    }

    let mut clusters: Vec<FuzzyCluster> = Vec::new();
    for (cid, mut mems) in members.into_iter().enumerate() {
        if mems.is_empty() {
            continue;
        }
        mems.sort_by(|&a, &b| prepared[a].raw.id.cmp(&prepared[b].raw.id));
        let member_ids: Vec<String> = mems.iter().map(|&i| prepared[i].raw.id.clone()).collect();
        let confs = &cluster_edge_confs[cid];
        let avg_edge_confidence = if confs.is_empty() {
            1.0
        } else {
            confs.iter().sum::<f32>() / confs.len() as f32
        };
        clusters.push(FuzzyCluster {
            cluster_id: clusters.len(),
            member_ids,
            avg_edge_confidence,
        });
    }
    clusters.sort_by(|a, b| a.member_ids.first().cmp(&b.member_ids.first()));
    for (i, c) in clusters.iter_mut().enumerate() {
        c.cluster_id = i;
    }

    FuzzyClusterResult {
        clusters,
        accepted_edges,
        blocked_merges,
    }
}

// ── CLI: `xerj corpus match-identities` ──────────────────────────────────────

const MATCH_USAGE: &str = "\
usage: xerj corpus match-identities --input <JSONL> [OPTIONS]

Resolve fuzzy cross-source identities across multi-platform profile records.

OPTIONS:
    --input <FILE>            input JSONL file of profile records (required)
    --threshold <F32>         confidence threshold in [0, 1] (default 0.7)
    --out <FILE>              write output to FILE instead of stdout
    --cluster                 run hub-safe transitive clustering
    --max-cluster-size <N>    maximum members per cluster (default 8)
    --max-node-fanout <N>     maximum accepted edges per node (default 6)
    --allow-same-platform     allow matching records on the same platform
    --json                    emit a single JSON report `{edges, clusters, stats}`
    -h, --help                show this help message
";

#[derive(Debug, PartialEq)]
struct MatchCliArgs {
    input: String,
    threshold: f32,
    out: Option<String>,
    cluster: bool,
    max_cluster_size: usize,
    max_node_fanout: usize,
    allow_same_platform: bool,
    as_json: bool,
}

fn parse_cli_args(args: &[String]) -> Result<Option<MatchCliArgs>, String> {
    let mut a = MatchCliArgs {
        input: String::new(),
        threshold: FuzzyMatchConfig::default().threshold,
        out: None,
        cluster: false,
        max_cluster_size: FuzzyClusterConfig::default().max_cluster_size,
        max_node_fanout: FuzzyClusterConfig::default().max_node_fanout,
        allow_same_platform: false,
        as_json: false,
    };
    let mut it = args.iter().cloned();
    let val = |flag: &str, v: Option<String>| -> Result<String, String> {
        v.filter(|s| !s.starts_with("--"))
            .ok_or_else(|| format!("{flag} needs a value"))
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" | "help" => return Ok(None),
            "--input" => a.input = val("--input", it.next())?,
            "--threshold" => {
                let raw = val("--threshold", it.next())?;
                let v: f32 = raw
                    .parse()
                    .map_err(|_| format!("--threshold must be a float, got {raw:?}"))?;
                if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                    return Err(format!("--threshold must be in [0, 1], got {v}"));
                }
                a.threshold = v;
            }
            "--out" => a.out = Some(val("--out", it.next())?),
            "--cluster" => a.cluster = true,
            "--max-cluster-size" => {
                let raw = val("--max-cluster-size", it.next())?;
                let v: usize = raw
                    .parse()
                    .map_err(|_| format!("--max-cluster-size needs a positive int, got {raw:?}"))?;
                if v == 0 {
                    return Err("--max-cluster-size must be >= 1".into());
                }
                a.max_cluster_size = v;
            }
            "--max-node-fanout" => {
                let raw = val("--max-node-fanout", it.next())?;
                let v: usize = raw
                    .parse()
                    .map_err(|_| format!("--max-node-fanout needs a positive int, got {raw:?}"))?;
                if v == 0 {
                    return Err("--max-node-fanout must be >= 1".into());
                }
                a.max_node_fanout = v;
            }
            "--allow-same-platform" => a.allow_same_platform = true,
            "--json" => a.as_json = true,
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    if a.input.is_empty() {
        return Err("--input <jsonl> is required".into());
    }
    Ok(Some(a))
}

/// Load profile records from a JSONL file.
pub fn load_profiles_jsonl(path: &str) -> Result<Vec<IdentityProfile>, String> {
    let f = File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    let mut out = Vec::new();
    for (idx, line) in BufReader::new(f).lines().enumerate() {
        let line = line.map_err(|e| format!("{path}:{}: read error: {e}", idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: IdentityProfile = serde_json::from_str(trimmed)
            .map_err(|e| format!("{path}:{}: invalid profile JSON: {e}", idx + 1))?;
        out.push(rec);
    }
    Ok(out)
}

/// CLI entrypoint for `xerj corpus match-identities`.
/// Returns 0 on success, 1 on runtime/IO error, 2 on usage error.
pub fn run_match_identities_cli(args: &[String]) -> i32 {
    let a = match parse_cli_args(args) {
        Ok(Some(a)) => a,
        Ok(None) => {
            print!("{MATCH_USAGE}");
            return 0;
        }
        Err(e) => {
            eprintln!("xerj corpus match-identities: {e}\n\n{MATCH_USAGE}");
            return 2;
        }
    };

    let profiles = match load_profiles_jsonl(&a.input) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("xerj corpus match-identities: {e}");
            return 1;
        }
    };

    let match_cfg = FuzzyMatchConfig {
        threshold: a.threshold,
        allow_same_platform: a.allow_same_platform,
    };
    let edges = match_profiles(&profiles, &match_cfg);

    let cluster_res = if a.cluster || a.as_json {
        let cluster_cfg = FuzzyClusterConfig {
            max_cluster_size: a.max_cluster_size,
            max_node_fanout: a.max_node_fanout,
            allow_same_platform_in_cluster: a.allow_same_platform,
            enforce_pairwise_compatibility: true,
        };
        Some(cluster_identities(&profiles, &edges, &cluster_cfg))
    } else {
        None
    };

    let mut payload = String::new();
    if a.as_json {
        let cr = cluster_res.as_ref().expect("computed when as_json");
        let multi_clusters = cr
            .clusters
            .iter()
            .filter(|c| c.member_ids.len() > 1)
            .count();
        let report = serde_json::json!({
            "input": a.input,
            "threshold": a.threshold,
            "profiles": profiles.len(),
            "edges_count": edges.len(),
            "multi_member_clusters": multi_clusters,
            "blocked_merges_count": cr.blocked_merges.len(),
            "edges": edges,
            "clusters": cr.clusters,
            "blocked_merges": cr.blocked_merges,
        });
        payload = serde_json::to_string_pretty(&report).unwrap_or_default();
        payload.push('\n');
    } else if a.cluster {
        let cr = cluster_res.as_ref().expect("computed when cluster");
        for c in &cr.clusters {
            if let Ok(line) = serde_json::to_string(c) {
                payload.push_str(&line);
                payload.push('\n');
            }
        }
    } else {
        for e in &edges {
            if let Ok(line) = serde_json::to_string(e) {
                payload.push_str(&line);
                payload.push('\n');
            }
        }
    }

    if let Some(out_path) = &a.out {
        match File::create(out_path).and_then(|mut f| f.write_all(payload.as_bytes())) {
            Ok(()) => {
                eprintln!(
                    "xerj corpus match-identities: {} profiles -> {} edges (threshold {:.2}) written to {}",
                    profiles.len(),
                    edges.len(),
                    a.threshold,
                    out_path
                );
            }
            Err(e) => {
                eprintln!("xerj corpus match-identities: cannot write {out_path}: {e}");
                return 1;
            }
        }
    } else {
        print!("{payload}");
    }
    0
}

// Keep unused-import-free helper map for deterministic reporting if needed.
#[allow(dead_code)]
fn _signal_histogram(edges: &[FuzzyIdentityEdge]) -> BTreeMap<String, usize> {
    let mut hist = BTreeMap::new();
    for e in edges {
        let unique: BTreeSet<&str> = e.matched_signals.iter().map(String::as_str).collect();
        for s in unique {
            *hist.entry(s.to_string()).or_insert(0) += 1;
        }
    }
    hist
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(
        id: &str,
        platform: &str,
        handle: &str,
        display_name: &str,
        bio: &str,
        urls: &[&str],
    ) -> IdentityProfile {
        IdentityProfile {
            id: id.to_string(),
            platform: platform.to_string(),
            handle: handle.to_string(),
            display_name: display_name.to_string(),
            bio: bio.to_string(),
            urls: urls.iter().map(|s| s.to_string()).collect(),
            url: None,
            location: None,
        }
    }

    #[test]
    fn normalizes_handles_affixes_and_urls() {
        assert_eq!(normalize_handle("@Alice_Dev"), "alicedev");
        assert_eq!(normalize_handle("u/alice-dev"), "alicedev");
        assert_eq!(normalize_handle("@alice@fosstodon.org"), "alice");
        assert_eq!(strip_handle_affixes("realalicechen99"), "alicechen");
        assert_eq!(strip_handle_affixes("alicechendev"), "alicechen");

        let cu = canonicalize_url("https://www.AliceChen.dev/about/?ref=gh#top").unwrap();
        assert_eq!(cu.host, "alicechen.dev");
        assert_eq!(cu.path, "about");
        assert!(!cu.multi_tenant);
        assert!(canonicalize_url("https://github.com/").is_none());
        assert!(canonicalize_url("https://github.com/alicechen").is_some());
    }

    #[test]
    fn bio_cross_ref_matches_even_with_different_handles() {
        let gh = profile(
            "gh:1",
            "github",
            "ferris_builder",
            "Priya Nair",
            "Systems programmer. Videos at https://youtube.com/@priyacodes",
            &[],
        );
        let yt = profile(
            "yt:1",
            "youtube",
            "@priyacodes",
            "Priya Systems Channel",
            "Rust tutorials and deep dives",
            &[],
        );
        let edges = match_profiles(&[gh, yt], &FuzzyMatchConfig::default());
        assert_eq!(edges.len(), 1);
        assert!(edges[0].confidence >= 0.85, "got {}", edges[0].confidence);
        assert!(edges[0]
            .matched_signals
            .iter()
            .any(|s| s == "bio_cross_ref"));
    }

    #[test]
    fn personal_url_matches_while_shared_company_url_does_not_false_merge() {
        let p1 = profile(
            "gh:alice",
            "github",
            "achen_rs",
            "Alice Chen",
            "Rust compiler dev",
            &["https://alicechen.dev"],
        );
        let p2 = profile(
            "x:alice",
            "x",
            "@alice_builds",
            "Alice C.",
            "Tweeting about Rust",
            &["https://www.alicechen.dev/blog"],
        );
        // Two coworkers on GitHub + one on X all sharing their company URL:
        let c1 = profile(
            "gh:bob",
            "github",
            "bmartinez",
            "Bob Martinez",
            "Engineer at @acmecorp",
            &["https://acme-widgets.example"],
        );
        let c2 = profile(
            "gh:carol",
            "github",
            "cwu_eng",
            "Carol Wu",
            "Staff SWE at @acmecorp",
            &["https://acme-widgets.example"],
        );
        let c3 = profile(
            "x:dan",
            "twitter",
            "dpatel_ops",
            "Dan Patel",
            "SRE at @acmecorp",
            &["https://acme-widgets.example"],
        );

        let edges = match_profiles(&[p1, p2, c1, c2, c3], &FuzzyMatchConfig::default());
        assert_eq!(
            edges.len(),
            1,
            "only alice's personal domain should match: {edges:?}"
        );
        assert_eq!(edges[0].left_id, "gh:alice");
        assert_eq!(edges[0].right_id, "x:alice");
    }

    #[test]
    fn hard_negative_lookalikes_are_rejected() {
        // Same common first name, different last name, similar handle prefix.
        let a = profile(
            "gh:alex1",
            "github",
            "alexs_dev",
            "Alex Smith",
            "Backend engineer",
            &[],
        );
        let b = profile(
            "rd:alex2",
            "reddit",
            "alexs_tech",
            "Alex Sanders",
            "Hardware enthusiast",
            &[],
        );
        // Same full common name, unrelated handles, no shared URL/bio.
        let c = profile(
            "gh:dkim1",
            "github",
            "dkim_kernel",
            "David Kim",
            "Linux kernel hacking",
            &[],
        );
        let d = profile(
            "yt:dkim2",
            "youtube",
            "davidkimphoto",
            "David Kim",
            "Landscape photography",
            &[],
        );
        // Employee mentioning org @handle in bio must not merge with org account.
        let emp = profile(
            "x:emp",
            "twitter",
            "sara_codes",
            "Sara Lopez",
            "Working at @xerjsearch on Rust",
            &[],
        );
        let org = profile(
            "gh:org",
            "github",
            "xerjsearch",
            "XERJ Search",
            "Unified search engine",
            &[],
        );

        let edges = match_profiles(&[a, b, c, d, emp, org], &FuzzyMatchConfig::default());
        assert!(
            edges.is_empty(),
            "hard negative lookalikes must not match at default threshold: {edges:?}"
        );
    }

    #[test]
    fn transitive_clustering_blocks_hub_node_false_merges() {
        // Suppose a noisy hub record has synthetic edges to two distinct GitHub
        // users with conflicting display names.
        let a = profile("gh:a", "github", "jdoe_rust", "Jane Doe", "", &[]);
        let b = profile("gh:b", "github", "jdoe_py", "John Doe", "", &[]);
        let hub = profile("yt:hub", "youtube", "jdoe", "J. Doe", "", &[]);

        let synthetic_edges = vec![
            FuzzyIdentityEdge {
                left_id: "gh:a".into(),
                right_id: "yt:hub".into(),
                confidence: 0.85,
                evidence: vec![],
                matched_signals: vec!["handle_affix_stripped".into()],
            },
            FuzzyIdentityEdge {
                left_id: "gh:b".into(),
                right_id: "yt:hub".into(),
                confidence: 0.78,
                evidence: vec![],
                matched_signals: vec!["handle_affix_stripped".into()],
            },
        ];

        let res = cluster_identities(
            &[a, b, hub],
            &synthetic_edges,
            &FuzzyClusterConfig::default(),
        );
        assert_eq!(res.blocked_merges.len(), 1);
        assert_eq!(res.blocked_merges[0].reason, "same_platform_collision");
        // gh:a and gh:b must NOT land in the same cluster.
        assert!(!res
            .clusters
            .iter()
            .any(|c| c.member_ids.contains(&"gh:a".to_string())
                && c.member_ids.contains(&"gh:b".to_string())));

        // Even across different platforms, conflicting full names block transitive chaining.
        let x = profile("gh:x", "github", "sam_dev", "Sam Rivera", "", &[]);
        let y = profile("rd:y", "reddit", "sam_ops", "Sam Patel", "", &[]);
        let bridge = profile("yt:z", "youtube", "sam", "Sam", "", &[]);
        let bridge_edges = vec![
            FuzzyIdentityEdge {
                left_id: "gh:x".into(),
                right_id: "yt:z".into(),
                confidence: 0.82,
                evidence: vec![],
                matched_signals: vec!["test".into()],
            },
            FuzzyIdentityEdge {
                left_id: "rd:y".into(),
                right_id: "yt:z".into(),
                confidence: 0.76,
                evidence: vec![],
                matched_signals: vec!["test".into()],
            },
        ];
        let res2 = cluster_identities(
            &[x, y, bridge],
            &bridge_edges,
            &FuzzyClusterConfig::default(),
        );
        assert_eq!(res2.blocked_merges.len(), 1);
        assert_eq!(res2.blocked_merges[0].reason, "pairwise_incompatible");
    }

    #[test]
    fn cli_end_to_end_writes_edges_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("profiles.jsonl");
        let output = dir.path().join("edges.jsonl");
        std::fs::write(
            &input,
            concat!(
                r#"{"id":"gh:kiran","platform":"github","handle":"kiran_kulkarni","display_name":"Kiran Kulkarni","bio":"Rust & IR","urls":["https://kirankulkarni.dev"]}"#,
                "\n",
                r#"{"id":"yt:kiran","platform":"youtube","handle":"@kirankulkarni_yt","display_name":"Kiran Kulkarni","bio":"Search engine talks","urls":["https://kirankulkarni.dev"]}"#,
                "\n",
                r#"{"id":"rd:stranger","platform":"reddit","handle":"kiran_gaming","display_name":"Kiran Mehta","bio":"Valorant clips","urls":[]}"#,
                "\n",
            ),
        )
        .unwrap();

        let args: Vec<String> = vec![
            "--input".into(),
            input.to_string_lossy().into_owned(),
            "--threshold".into(),
            "0.7".into(),
            "--out".into(),
            output.to_string_lossy().into_owned(),
        ];
        assert_eq!(run_match_identities_cli(&args), 0);

        let lines: Vec<String> = std::fs::read_to_string(&output)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines.len(), 1);
        let edge: FuzzyIdentityEdge = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(edge.left_id, "gh:kiran");
        assert_eq!(edge.right_id, "yt:kiran");
        assert!(edge.confidence >= 0.9);
    }
}
