//! Unified diff with the matching rules of Python's `difflib`.
//!
//! A diff is part of a bug record, and which of several equally valid diffs you get depends on the algorithm. This one
//! takes the longest matching block first and ignores very common lines ("popular": over 1% of a text of 200 lines or
//! more) as anchors, which also keeps it fast on long files.

use std::collections::HashMap;

struct Match {
    a: usize,
    b: usize,
    size: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Tag {
    Equal,
    Replace,
    Delete,
    Insert,
}

#[derive(Clone, Copy)]
struct Op {
    tag: Tag,
    a: (usize, usize),
    b: (usize, usize),
}

struct Matcher<'t> {
    a: &'t [&'t str],
    b: &'t [&'t str],
    /// Line -> its positions in `b`, ascending, without popular lines.
    positions: HashMap<&'t str, Vec<usize>>,
}

impl<'t> Matcher<'t> {
    fn new(a: &'t [&'t str], b: &'t [&'t str]) -> Self {
        let mut positions: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, line) in b.iter().enumerate() {
            positions.entry(line).or_default().push(i);
        }
        if b.len() >= 200 {
            let limit = b.len() / 100 + 1;
            positions.retain(|_, at| at.len() <= limit);
        }
        Matcher { a, b, positions }
    }

    /// The longest block common to both ranges; the first one when several are equally long.
    fn longest(&self, a: (usize, usize), b: (usize, usize)) -> Match {
        let mut best = Match {
            a: a.0,
            b: b.0,
            size: 0,
        };
        // run[j]: length of the common run that ends at the previous line of `a` and at b[j]
        let mut run: HashMap<usize, usize> = HashMap::new();
        for i in a.0..a.1 {
            let mut next = HashMap::new();
            let hits = self.positions.get(self.a[i]).map_or(&[][..], Vec::as_slice);
            let from = hits.partition_point(|&j| j < b.0);
            for &j in hits[from..].iter().take_while(|&&j| j < b.1) {
                let k = 1 + j
                    .checked_sub(1)
                    .and_then(|p| run.get(&p))
                    .copied()
                    .unwrap_or(0);
                next.insert(j, k);
                if k > best.size {
                    best = Match {
                        a: i + 1 - k,
                        b: j + 1 - k,
                        size: k,
                    };
                }
            }
            run = next;
        }
        // Popular lines were not anchors, but they may extend the block.
        while best.a > a.0 && best.b > b.0 && self.a[best.a - 1] == self.b[best.b - 1] {
            best.a -= 1;
            best.b -= 1;
            best.size += 1;
        }
        while best.a + best.size < a.1
            && best.b + best.size < b.1
            && self.a[best.a + best.size] == self.b[best.b + best.size]
        {
            best.size += 1;
        }
        best
    }

    /// Every matching block in order, adjacent ones joined, closed by an empty block at the end of both texts.
    fn blocks(&self) -> Vec<Match> {
        let mut todo = vec![((0, self.a.len()), (0, self.b.len()))];
        let mut found = Vec::new();
        while let Some((a, b)) = todo.pop() {
            let m = self.longest(a, b);
            if m.size == 0 {
                continue;
            }
            if a.0 < m.a && b.0 < m.b {
                todo.push(((a.0, m.a), (b.0, m.b)));
            }
            if m.a + m.size < a.1 && m.b + m.size < b.1 {
                todo.push(((m.a + m.size, a.1), (m.b + m.size, b.1)));
            }
            found.push(m);
        }
        found.sort_by_key(|m| (m.a, m.b, m.size));
        let mut out: Vec<Match> = Vec::with_capacity(found.len() + 1);
        for m in found {
            match out.last_mut() {
                Some(last) if last.a + last.size == m.a && last.b + last.size == m.b => {
                    last.size += m.size
                }
                _ => out.push(m),
            }
        }
        out.push(Match {
            a: self.a.len(),
            b: self.b.len(),
            size: 0,
        });
        out
    }

    fn ops(&self) -> Vec<Op> {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        for m in self.blocks() {
            let tag = match (i < m.a, j < m.b) {
                (true, true) => Some(Tag::Replace),
                (true, false) => Some(Tag::Delete),
                (false, true) => Some(Tag::Insert),
                (false, false) => None,
            };
            if let Some(tag) = tag {
                out.push(Op {
                    tag,
                    a: (i, m.a),
                    b: (j, m.b),
                });
            }
            (i, j) = (m.a + m.size, m.b + m.size);
            if m.size > 0 {
                out.push(Op {
                    tag: Tag::Equal,
                    a: (m.a, i),
                    b: (m.b, j),
                });
            }
        }
        out
    }

    /// Changes with up to `n` lines of context, split where more than `2n` unchanged lines separate them.
    fn hunks(&self, n: usize) -> Vec<Vec<Op>> {
        let mut ops = self.ops();
        if let Some(first) = ops.first_mut().filter(|o| o.tag == Tag::Equal) {
            first.a.0 = first.a.0.max(first.a.1.saturating_sub(n));
            first.b.0 = first.b.0.max(first.b.1.saturating_sub(n));
        }
        if let Some(last) = ops.last_mut().filter(|o| o.tag == Tag::Equal) {
            last.a.1 = last.a.1.min(last.a.0 + n);
            last.b.1 = last.b.1.min(last.b.0 + n);
        }
        let mut out = Vec::new();
        let mut hunk: Vec<Op> = Vec::new();
        for mut op in ops {
            if op.tag == Tag::Equal && op.a.1 - op.a.0 > 2 * n {
                hunk.push(Op {
                    tag: Tag::Equal,
                    a: (op.a.0, op.a.1.min(op.a.0 + n)),
                    b: (op.b.0, op.b.1.min(op.b.0 + n)),
                });
                out.push(std::mem::take(&mut hunk));
                op.a.0 = op.a.0.max(op.a.1.saturating_sub(n));
                op.b.0 = op.b.0.max(op.b.1.saturating_sub(n));
            }
            hunk.push(op);
        }
        out.push(hunk);
        out.retain(|h| h.iter().any(|o| o.tag != Tag::Equal));
        out
    }
}

fn range((start, stop): (usize, usize)) -> String {
    match stop - start {
        1 => format!("{}", start + 1),
        0 => format!("{start},0"),
        n => format!("{},{n}", start + 1),
    }
}

/// The unified diff of two texts, lines joined with `\n` and no final newline. Empty when they are equal.
pub(super) fn unified(before: &str, after: &str, path: &str, context: usize) -> String {
    if before == after {
        return String::new();
    }
    let a: Vec<&str> = before.split('\n').collect();
    let b: Vec<&str> = after.split('\n').collect();
    let mut out = format!("--- a/{path}\n+++ b/{path}");
    let mut push = |sign: &str, lines: &[&str]| {
        for line in lines {
            out.push('\n');
            out.push_str(sign);
            out.push_str(line);
        }
    };
    for hunk in Matcher::new(&a, &b).hunks(context) {
        let (first, last) = (hunk[0], hunk[hunk.len() - 1]);
        let header = format!(
            "@@ -{} +{} @@",
            range((first.a.0, last.a.1)),
            range((first.b.0, last.b.1))
        );
        push("", &[&header]);
        for op in hunk {
            if op.tag == Tag::Equal {
                push(" ", &a[op.a.0..op.a.1]);
                continue;
            }
            push("-", &a[op.a.0..op.a.1]);
            push("+", &b[op.b.0..op.b.1]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::unified;

    #[test]
    fn hunks_and_ranges() {
        let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl";
        let after = "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\nm";
        assert_eq!(
            unified(before, after, "x.c", 3),
            "--- a/x.c\n+++ b/x.c\n@@ -1,5 +1,5 @@\n a\n-b\n+B\n c\n d\n e\n@@ -10,3 +10,4 @@\n j\n k\n l\n+m"
        );
        assert_eq!(unified("a", "a", "x.c", 3), "");
        assert_eq!(
            unified("", "a\nb", "x", 3),
            "--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n-\n+a\n+b"
        );
    }

    /// Expected text comes from Python's difflib.
    #[test]
    fn longest_block_wins() {
        assert_eq!(
            unified("a\nb", "a\nc\na\nb", "x", 1),
            "--- a/x\n+++ b/x\n@@ -1 +1,3 @@\n+a\n+c\n a"
        );
    }
}
