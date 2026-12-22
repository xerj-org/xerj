//! What a fix added: conditions, locks, reference counts, cleared memory.
//!
//! Two syntax trees are compared. A guard is a syntactic fact about the new code, not proof that it closed the hole.

use std::collections::{BTreeSet, HashMap};

use tree_sitter::{Node, Parser, Tree};

use super::functions::CAnalyzer;
use super::pytext::{collapse, longer_than, prefix, re, strip};

/// Longest condition or call kept as evidence.
const TEXT_MAX: usize = 300;

/// Occurrences of each (kind, text) in one function.
type Guards = HashMap<(&'static str, String), usize>;

/// Kinds where moving a call is a fix in itself: it then happens before or after something else.
const ORDER_MATTERS: [&str; 5] = [
    "locking",
    "refcount",
    "zeroing",
    "priv-check",
    "release-order",
];

const ZEROING_CALLS: [&str; 10] = [
    "bzero",
    "memset",
    "explicit_bzero",
    "__builtin_bzero",
    "__builtin_memset",
    "clrbuf",
    "bus_space_set_region_1",
    "vm_page_zero",
    "pmap_zero_page",
    "arc4rand",
];

fn is_lock(f: &str) -> bool {
    // "lock" is part of many other words.
    !["assert", "init", "destroy", "owned", "clock", "block"].iter().any(|w| f.contains(w))
        && re!(r"lock|LOCK|epoch|critical|^spl|vn_(start|finished)_write|busy_acquire|rangelock|sx_x|cv_wait|sbwait").is_match(f)
        && re!(r"^(?:\w*(?:lock|LOCK)(?:_\w+)?|[sx]_?x?(?:lock|unlock)\w*|\w+_(?:enter|exit)|splx|spl(?:net|bio|high|vm|imp|tty|clock)|vn_start_write|vn_finished_write|vm_page_x?busy_acquire|sbwait|cv_wait\w*)$").is_match(f)
}

fn is_priv_check(f: &str) -> bool {
    re!(r"^(priv_check\w*|suser\w*|securelevel_g[te]|p_can\w+|cr_can\w+|cr_seeother\w*|prison_(?:check|priv|allow|flag|local|remote|if|saddrsel)\w*|jailed\w*|vaccess\w*|VOP_ACCESSX?|cap_(?:check|rights|ioctl|fcntl)\w*|CAP_\w+|IN_CAPABILITY_MODE|groupmember|mac_\w+_check\w*|p_trespass|CHECKIO|p_canioctl|netlink_check\w*|nlp_has_priv|ifnet_check\w*)$").is_match(f)
}

/// The kind of guard a call to `f` is, if any. The first match wins.
fn call_kind(f: &str) -> Option<&'static str> {
    if re!(r"^(KASSERT|MPASS\d?|VNASSERT|VNPASS|\w*_ASSERT\w*|\w+_assert\w*|ASSERT|VERIFY\w*|CTASSERT|_Static_assert)$").is_match(f) {
        Some("assert")
    } else if re!(r"^(mallocarray\w*|reallocarray|__builtin_\w+_overflow|WOULD_OVERFLOW|howmany_overflow)$").is_match(f) {
        Some("overflow-check")
    } else if ZEROING_CALLS.contains(&f) {
        Some("zeroing")
    } else if is_priv_check(f) {
        Some("priv-check")
    } else if re!(r"^(refcount_\w+|cr(?:hold|free|get|copy)\w*|vref\w*|vrele\w*|vput|vhold\w*|vdrop\w*|vget\w*|fhold\w*|fdrop\w*|fget\w*|soref|sorele|\w+_(?:ref|rele|hold|unhold|drop|addref|release|acquire)(?:_\w+)?|PHOLD|_PHOLD|PRELE|_PRELE|pr(?:ison)?_(?:hold|free)\w*|ifa_(?:ref|free)|if_(?:ref|rele)\w*|\w+_(?:REF|UNREF|ADDREF|REMREF|RELE|HOLD))$").is_match(f) {
        Some("refcount")
    } else if is_lock(f) {
        Some("locking")
    } else if re!(r"^(min|MIN|imin|umin|ulmin|lmin|qmin|omin|szmin|ummin|nitems|strlcpy|strlcat|snprintf|strnlen|m_pullup|m_unshare|copyinstr)$").is_match(f) {
        Some("bounded-op")
    } else if re!(r"^(free|zfree|m_freem?|uma_zfree\w*|contigfree|callout_(?:drain|stop)|taskqueue_drain\w*|cv_broadcast|wakeup|epoch_\w*(?:wait|call|drain)\w*|knlist_\w+|seldrain|funsetown)$").is_match(f) {
        Some("release-order")
    } else {
        None
    }
}

/// Source text without comments, on one line.
fn node_text(node: Node, src: &str) -> String {
    let text = src.get(node.byte_range()).unwrap_or("");
    let bare = re!(r"(?s)/\*.*?\*/|//[^\n]*").replace_all(text, " ");
    strip(&collapse(&bare)).to_owned()
}

fn field_text(node: Node, field: &str, src: &str) -> String {
    node.child_by_field_name(field)
        .map_or(String::new(), |n| node_text(n, src))
}

/// The operator of a binary or unary expression.
fn operator(node: Node) -> &'static str {
    node.child_by_field_name("operator")
        .map_or("", |n| n.kind())
}

fn unparen(mut node: Node) -> Node {
    while node.kind() == "parenthesized_expression" {
        let inner = match node.named_child(0) {
            Some(n) if n.kind() == "comment" => {
                node.named_child(node.named_child_count() as u32 - 1)
            }
            n => n,
        };
        match inner {
            Some(n) => node = n,
            None => break,
        }
    }
    node
}

/// The conditions joined by `&&` and `||`.
fn leaves(condition: Node) -> Vec<Node> {
    let mut todo = vec![condition];
    let mut out = Vec::new();
    while let Some(node) = todo.pop() {
        let node = unparen(node);
        if node.kind() == "binary_expression" && matches!(operator(node), "&&" | "||") {
            todo.extend(node.child_by_field_name("left"));
            todo.extend(node.child_by_field_name("right"));
        } else {
            out.push(node);
        }
    }
    out
}

/// Visit a node and everything below it, without recursion: untrusted code can nest very deeply.
fn walk<'t>(root: Node<'t>, mut visit: impl FnMut(Node<'t>)) {
    let mut cursor = root.walk();
    loop {
        visit(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn condition_kind(node: Node, src: &str) -> &'static str {
    let text = node_text(node, src);
    let mut has_priv_call = false;
    walk(node, |n| {
        if n.kind() == "call_expression" && !has_priv_call {
            has_priv_call = is_priv_check(&field_text(n, "function", src));
        }
    });
    if has_priv_call
        || re!(r"\bcr_uid\b|\bcr_ruid\b|P_SUGID|P2_NOTRACE|PRIV_\w+|\bjailed\(|securelevel")
            .is_match(&text)
    {
        return "priv-check";
    }
    if node.kind() == "binary_expression" {
        let op = operator(node);
        let right = field_text(node, "right", src);
        match op {
            // "x > 0" and "x >= 0" ask for a value, not for a limit.
            ">" | ">=" if right == "0" => return "value-check",
            "<" | ">" | "<=" | ">=" => return "bounds-check",
            "==" | "!=" if right == "NULL" => return "null-check",
            _ => {}
        }
        if re!(r"\berror\b|\berr\b|\bret\b").is_match(&text) {
            return "error-check";
        }
        let left_is_mask = || {
            let left = node.child_by_field_name("left").map(unparen);
            left.is_some_and(|l| l.kind() == "binary_expression" && operator(l) == "&")
        };
        if op == "&" || (matches!(op, "==" | "!=") && left_is_mask()) {
            return "flag-check";
        }
    }
    if re!(r"^!?\(?(error|err|ret|rv|rc)\)?$").is_match(&text) {
        "error-check"
    } else if node.kind() == "unary_expression" && re!(r"^![\w.>\-\[\]]+$").is_match(&text) {
        "null-or-flag-check"
    } else {
        "value-check"
    }
}

fn parse(src: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_c::LANGUAGE.into()).ok()?;
    parser.parse(src, None)
}

fn guards(code: &str, c: &dyn CAnalyzer) -> Guards {
    let mut out = Guards::new();
    if code.is_empty() {
        return out;
    }
    let src = c.mask(code);
    let Some(tree) = parse(&src) else { return out };
    let mut add = |kind, text| *out.entry((kind, text)).or_default() += 1;
    walk(tree.root_node(), |node| match node.kind() {
        "if_statement"
        | "while_statement"
        | "do_statement"
        | "for_statement"
        | "conditional_expression" => {
            let Some(condition) = node.child_by_field_name("condition") else {
                return;
            };
            for leaf in leaves(condition) {
                let text = node_text(leaf, &src);
                if !text.is_empty() && !longer_than(&text, TEXT_MAX) {
                    let is_for = node.kind() == "for_statement";
                    add(
                        if is_for {
                            "loop-bound"
                        } else {
                            condition_kind(leaf, &src)
                        },
                        text,
                    );
                }
            }
        }
        "call_expression" => {
            let f = field_text(node, "function", &src);
            let mut text = node_text(node, &src);
            if longer_than(&text, TEXT_MAX) {
                text = format!("{}...", prefix(&text, TEXT_MAX - 3));
            }
            let zero_flag =
                !ZEROING_CALLS.contains(&f.as_str()) && re!(r"\bM_ZERO\b").is_match(&text);
            if let Some(kind) = call_kind(&f) {
                add(kind, text);
            }
            if zero_flag {
                add("zeroing", format!("{f}(... M_ZERO)"));
            }
        }
        "init_declarator" => {
            let value = node
                .child_by_field_name("value")
                .filter(|v| v.kind() == "initializer_list");
            if value.is_some_and(|v| re!(r"^\{\s*0?\s*,?\s*\}$").is_match(&node_text(v, &src))) {
                add("zeroing", node_text(node, &src));
            }
        }
        _ => {}
    });
    out
}

fn callee(call: &str) -> &str {
    call.split('(').next().unwrap_or("")
}

/// Guards that occur more often after the fix than before, as `kind: text`, and calls that only changed place, as
/// `moved kind: text`. `diff` is the unified diff between the two.
pub fn added_guards(before: &str, after: &str, diff: &str, c: &dyn CAnalyzer) -> Vec<String> {
    let old = guards(before, c);
    let added_lines: Vec<String> = diff
        .split('\n')
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .map(|l| strip(&collapse(&l[1..])).to_owned())
        .collect();
    let mut out = BTreeSet::new();
    for (key, n) in guards(after, c) {
        let (kind, text) = &key;
        if n > old.get(&key).copied().unwrap_or(0) {
            // Another call that releases something is only news when the function did not release that way before.
            let known = *kind == "release-order"
                && old
                    .keys()
                    .any(|(k, t)| *k == "release-order" && callee(t) == callee(text));
            if !known {
                out.insert(format!("{kind}: {text}"));
            }
        } else if ORDER_MATTERS.contains(kind)
            && added_lines.iter().any(|l| l.contains(text.as_str()))
        {
            out.insert(format!("moved {kind}: {text}"));
        }
    }
    out.into_iter().collect()
}

/// Names called directly in `code`, sorted.
pub(super) fn calls_of(code: &str, c: &dyn CAnalyzer) -> Vec<String> {
    let src = c.mask(code);
    let mut out = BTreeSet::new();
    if let Some(tree) = parse(&src) {
        walk(tree.root_node(), |n| {
            let f = n
                .child_by_field_name("function")
                .filter(|f| f.kind() == "identifier");
            if let Some(f) = f.filter(|_| n.kind() == "call_expression") {
                out.insert(node_text(f, &src));
            }
        });
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::super::functions::testing::PlainC;
    use super::*;

    fn added(before: &str, after: &str) -> Vec<String> {
        let wrap = |body: &str| format!("int\nf(struct s *p, int n)\n{{\n{body}\n}}\n");
        let (a, b) = (wrap(before), wrap(after));
        added_guards(
            &a,
            &b,
            &super::super::difflib::unified(&a, &b, "a.c", 3),
            &PlainC,
        )
    }

    #[test]
    fn conditions() {
        assert_eq!(
            added("g(n);", "if (p == NULL || /* c */ n >  MAX || !(p->flags & F) || (p->x & 1) != 0) return (1);\ng(n);"),
            ["bounds-check: n > MAX", "flag-check: (p->x & 1) != 0", "null-check: p == NULL", "value-check: !(p->flags & F)"]
        );
        assert_eq!(added("", "if (error) return (n);"), ["error-check: error"]);
        assert_eq!(
            added("", "if (n > 0 && !p->ok) g();"),
            ["null-or-flag-check: !p->ok", "value-check: n > 0"]
        );
        assert_eq!(
            added("", "for (i = 0; i < n; i++) g();"),
            ["loop-bound: i < n"]
        );
        assert_eq!(
            added("", "if (priv_check(td, PRIV_X) != 0) g();")[0],
            "priv-check: priv_check(td, PRIV_X)"
        );
    }

    #[test]
    fn calls_and_initialisers() {
        assert_eq!(
            added(
                "q = malloc(n, M_X, M_WAITOK);",
                "q = malloc(n, M_X, M_WAITOK | M_ZERO);"
            ),
            ["zeroing: malloc(... M_ZERO)"]
        );
        assert_eq!(
            added("struct s v;", "struct s v = { 0 };"),
            ["zeroing: v = { 0 }"]
        );
        assert_eq!(
            added("", "mtx_lock(&m); hardclock(1); lock_init(p);"),
            ["locking: mtx_lock(&m)"]
        );
        // A second free of the same kind is not reported, a moved one is.
        assert_eq!(
            added("free(p, M_X);", "free(q, M_X); free(p, M_X);"),
            ["moved release-order: free(p, M_X)"]
        );
    }

    #[test]
    fn deep_nesting_is_no_problem() {
        let deep = format!("if ({}a{}) g();", "(".repeat(20_000), ")".repeat(20_000));
        added("", &deep);
        let chain = format!("if (a{}) g();", " && a".repeat(20_000));
        assert_eq!(added("", &chain), ["value-check: a"]);
    }
}
