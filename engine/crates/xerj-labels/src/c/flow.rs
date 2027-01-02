//! Approximate data flow: which values an outsider controls, which are bounded, and what happens to a variable after a
//! given statement. All of it is syntactic and stays inside one function.

use super::func::{Call, Func, Step};
use super::rules::Roles;
use super::text;
use super::tree::{NodeId, F, K, ROOT};
use super::words::{self, Sym};
use std::collections::HashMap;

/// What limits a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// Nothing seen.
    None,
    /// Only an assertion, which a release build may leave out.
    Assertion,
    /// A test, a clamp or a constant.
    Runtime,
}

/// A comparison that mentions a path, and on which sides.
struct Mention {
    compare: u32,
    left: bool,
    right: bool,
}

/// Where each path could get a bound, so a query reads only what mentions it.
#[derive(Default)]
pub struct Bounds {
    compares: HashMap<Sym, Vec<Mention>>,
    /// First offset of a call that bounds the path itself.
    clamps: HashMap<Sym, u32>,
    /// `path = min(...)`: offset and node of the call.
    minimums: HashMap<Sym, Vec<u32>>,
    /// First offset at which this text is an argument of an unknown function called in an `if`.
    validated: HashMap<Sym, u32>,
    switches: HashMap<Sym, u32>,
}

/// Values that come from outside: symbol to the offset where they do. Offset 0 means from the start.
#[derive(Default)]
pub struct Taint {
    /// Variables that are, or point to, outside data.
    roots: HashMap<Sym, u32>,
    /// Single members.
    paths: HashMap<Sym, u32>,
}

/// How a variable is used at one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    Assigned,
    AddressTaken,
    Dereferenced,
    Argument,
    Tested,
    Other,
}

/// What to do with a use of a variable.
pub enum Follow {
    /// Look at the next one.
    Skip,
    /// The search ends without a result.
    Stop,
    /// This is the one.
    Take,
}

/// Statements looked at after a free or an allocation.
const FOLLOW_LIMIT: usize = 60;

/// Assignments followed backwards for a bound.
const BOUND_DEPTH: u8 = 3;

fn earliest(map: &mut HashMap<Sym, u32>, key: Sym, pos: u32) {
    let at = map.entry(key).or_insert(pos);
    *at = pos.min(*at);
}

impl Func<'_, '_> {
    // ---- bounds

    fn find_bounds(&self) -> Bounds {
        let mut b = Bounds::default();
        for (i, c) in self.compares.iter().enumerate() {
            let (left, right) = (self.atoms(c.left), self.atoms(c.right));
            for (atoms, is_left) in [(&left, true), (&right, false)] {
                for &a in atoms.iter() {
                    let seen = b.compares.entry(a).or_default();
                    if seen.last().is_none_or(|m| m.compare != i as u32) {
                        seen.push(Mention {
                            compare: i as u32,
                            left: false,
                            right: false,
                        });
                    }
                    if let Some(m) = seen.last_mut() {
                        m.left |= is_left;
                        m.right |= !is_left;
                    }
                }
            }
        }
        for c in &self.calls {
            let name = self.word(c.name);
            if let Some(path) = self.file.rules.taint.clamps.get(name.seen()) {
                earliest(&mut b.clamps, self.intern(path.as_bytes()), c.pos);
            }
            if c.callee.bounding {
                self.note_minimum(c, &mut b);
            }
            let known = c.callee.rule.is_some_and(|r| !r.roles.is_empty());
            if !known && self.tree.at(c.node).condition_of == Some(K::If) {
                for &a in self.args(c) {
                    earliest(&mut b.validated, self.sym(a), c.pos);
                }
            }
        }
        for n in 0..self.tree.len() {
            if self.tree.k(n) == K::Switch {
                if let Some(c) = self.tree.field(n, F::Condition) {
                    for &a in self.atoms(c).iter() {
                        earliest(&mut b.switches, a, self.tree.at(n).s);
                    }
                }
            }
        }
        b
    }

    /// `x = min(x, limit)` bounds `x`.
    fn note_minimum(&self, c: &Call, b: &mut Bounds) {
        let t = &self.tree;
        let mut n = Some(c.node);
        while let Some(x) = n {
            if self.spend(1).is_err() || t.k(x) == K::InitDeclarator || t.is_statement(x) {
                return;
            }
            if t.k(x) == K::Assignment {
                let Some(left) = t.field(x, F::Left) else {
                    return;
                };
                let target = self.sym(left);
                if self
                    .args(c)
                    .iter()
                    .any(|&a| self.atoms(a).contains(&target))
                {
                    b.minimums.entry(target).or_default().push(c.pos);
                }
                return;
            }
            n = t.parent(x);
        }
    }

    /// What limits `path` before offset `pos`.
    pub fn bound(&self, path: Sym, pos: u32) -> Step<Bound> {
        self.bound_at(path, pos, 0)
    }

    /// No bound of any kind before `pos`.
    pub fn unbounded(&self, path: Sym, pos: u32) -> Step<bool> {
        Ok(self.bound(path, pos)? == Bound::None)
    }

    fn bound_at(&self, path: Sym, pos: u32, depth: u8) -> Step<Bound> {
        let key = (path, pos, depth);
        if let Some(&b) = self.bound_memo.borrow().get(&key) {
            return Ok(b);
        }
        let b = self.find_bound(path, pos, depth)?;
        self.bound_memo.borrow_mut().insert(key, b);
        Ok(b)
    }

    fn find_bound(&self, path: Sym, pos: u32, depth: u8) -> Step<Bound> {
        self.spend(1)?;
        let b = self.bounds.get_or_init(|| self.find_bounds());
        let mut result = Bound::None;
        for m in b.compares.get(&path).map_or(&[][..], Vec::as_slice) {
            self.spend(1)?;
            if self.compares[m.compare as usize].pos >= pos {
                break;
            }
            match self.compare_bounds(m, pos) {
                Bound::Runtime => return Ok(Bound::Runtime),
                Bound::Assertion => result = Bound::Assertion,
                Bound::None => {}
            }
        }
        let before = |map: &HashMap<Sym, u32>, s: Sym| map.get(&s).is_some_and(|&p| p < pos);
        let root = self.root_of(path);
        let address = self.find(&[b"&", &*self.word(root).raw].concat());
        if before(&b.clamps, path)
            || before(&b.switches, path)
            || before(&b.validated, path)
            || before(&b.validated, root)
            || address.is_some_and(|a| before(&b.validated, a))
            || b.minimums
                .get(&path)
                .is_some_and(|m| m.iter().any(|&p| p < pos))
        {
            return Ok(Bound::Runtime);
        }
        // A value produced from a bounded or constant expression.
        let Some(last) = self.last_write(path, pos).filter(|_| depth < BOUND_DEPTH) else {
            return Ok(result);
        };
        let atoms = self.atoms(last.rhs);
        if atoms.is_empty() {
            return Ok(if self.is_unknown_call(last.rhs) {
                result
            } else {
                Bound::Runtime
            });
        }
        if atoms.contains(&path) {
            return Ok(result);
        }
        let hot: Vec<Sym> = atoms
            .iter()
            .copied()
            .filter(|&a| self.tainted(a, last.pos))
            .collect();
        let hot = if hot.is_empty() { &atoms[..] } else { &hot[..] };
        for &a in hot {
            if self.bound_at(a, last.pos, depth + 1)? != Bound::Runtime {
                return Ok(result);
            }
        }
        Ok(Bound::Runtime)
    }

    /// Does this comparison limit the path from above?
    fn compare_bounds(&self, m: &Mention, pos: u32) -> Bound {
        let c = &self.compares[m.compare as usize];
        let other = self.text(if m.left { c.right } else { c.left });
        let other = &*other.raw;
        if c.op.is_equality() && matches!(other, b"0" | b"NULL" | b"-1" | b"0L") {
            return Bound::None;
        }
        if c.op.is_relation() && matches!(other, b"0" | b"1") && !(m.left && m.right) {
            // A test of the sign or for zero is no upper bound: len < 1, n > 0.
            if m.left && matches!(c.op, K::Lt | K::Le | K::Gt)
                || m.right && matches!(c.op, K::Gt | K::Ge | K::Lt)
            {
                return Bound::None;
            }
        }
        let node = self.tree.at(c.node);
        if node.in_assert {
            return Bound::Assertion;
        }
        if node.condition_of.is_some_and(K::is_loop) {
            // "i < n" bounds i, not n, and only inside that loop.
            if m.left && matches!(c.op, K::Gt | K::Ge)
                || m.right && matches!(c.op, K::Lt | K::Le | K::Ne)
            {
                return Bound::None;
            }
            if self
                .tree
                .enclosing_loop(c.node)
                .is_some_and(|l| pos > self.tree.at(l).e)
            {
                return Bound::None;
            }
        }
        Bound::Runtime
    }

    /// An expression whose value is the result of some call that is not a clamp.
    fn is_unknown_call(&self, mut n: NodeId) -> bool {
        while matches!(self.tree.k(n), K::Cast | K::Paren) {
            let value = self.tree.field(n, F::Value);
            match value.or_else(|| self.tree.named_kids(n).next()) {
                Some(x) => n = x,
                None => return true,
            }
        }
        self.tree.k(n) == K::Call && !self.callee_at(n).bounding
    }

    // ---- taint

    /// Find the values that come from outside, and follow them through assignments.
    pub fn find_taint(&mut self) -> Step {
        let rules = self.file.rules;
        let mut roots: HashMap<Sym, u32> = HashMap::new();
        let mut paths: HashMap<Sym, u32> = HashMap::new();
        for p in &rules.taint.params {
            let applies =
                |c: &super::pattern::Pat| self.params.iter().any(|q| c.is_match(&text::seen(q)));
            if !p.if_param.as_ref().is_none_or(applies) {
                continue;
            }
            for (&name, ty) in &self.param_types {
                if p.name.is_match(self.word(name).seen()) && p.ty.is_match(ty.seen()) {
                    roots.insert(name, 0);
                }
            }
        }
        for c in &self.calls {
            let Some(rule) = c.callee.rule else { continue };
            let from_user = rule.roles.any(Roles::TAINTS_DST);
            let on = if from_user {
                rules.taint.fetch
            } else {
                rules.taint.packet
            };
            let kernel_arg = rule.arg_for(Roles::TAINTS_DST, rule.kernel_arg);
            let kernel_arg = kernel_arg.or(rule.arg_for(Roles::TAINTS_DST_PACKET, rule.kernel_arg));
            let Some(&dst) = kernel_arg.filter(|_| on).and_then(|k| self.args(c).get(k)) else {
                continue;
            };
            let dst = self.text(dst);
            let dst = words::after_casts(&dst.raw, false);
            match dst.strip_prefix(b"&") {
                Some(d) if text::all_word(d) => roots.entry(self.intern(d)).or_insert(c.pos),
                Some(d) if words::is_path(d) => paths.entry(self.intern(d)).or_insert(c.pos),
                None if text::all_word(dst) => roots.entry(self.intern(dst)).or_insert(c.pos),
                _ => continue,
            };
        }
        self.taint = Taint { roots, paths };
        for _ in 0..3 {
            let mut changed = false;
            for i in 0..self.assigns.len() {
                self.spend(1)?;
                changed |= self.propagate(i);
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }

    /// Carry taint over one assignment; true when something new is tainted.
    fn propagate(&mut self, i: usize) -> bool {
        let a = &self.assigns[i];
        let (pos, lhs, rhs) = (a.pos, a.lhs, a.rhs);
        if !a.plain || self.taint.paths.contains_key(&lhs) || self.taint.roots.contains_key(&lhs) {
            return false;
        }
        let target = self.word(lhs);
        let source = self.tree.strip_casts(rhs);
        let kind = self.tree.k(source);
        let packet = kind == K::Call && self.file.rules.taint.packet && {
            let rule = self.callee_at(source).rule;
            rule.is_some_and(|r| r.roles.any(Roles::ANY_WIRE_PTR))
        };
        let alias = kind == K::Identifier && self.taint.roots.contains_key(&self.sym(source));
        if packet || alias {
            if text::all_word(&target.raw) {
                self.taint.roots.insert(lhs, pos);
                return true;
            }
            return false;
        }
        if words::is_path(&target.raw) && self.any_tainted(rhs) {
            self.taint.paths.insert(lhs, pos);
            return true;
        }
        false
    }

    fn any_tainted(&self, expr: NodeId) -> bool {
        self.atoms(expr)
            .iter()
            .any(|&a| self.taint_source(a).is_some())
    }

    /// Where `path` got its outside value.
    fn taint_source(&self, path: Sym) -> Option<u32> {
        if let Some(&p) = self.taint.paths.get(&path) {
            return Some(p);
        }
        if self.file.rules.taint.paths.contains(self.word(path).seen()) {
            return Some(0);
        }
        let root = self.root_of(path);
        let &from = self.taint.roots.get(&root)?;
        let is_pointer = || {
            self.param_types
                .get(&root)
                .is_some_and(|t| t.raw.contains(&b'*'))
                || self.locals.get(&root).is_some_and(|l| l.pointer)
        };
        // The pointer itself is ours; what it points to is not.
        if path == root && is_pointer() {
            None
        } else {
            Some(from)
        }
    }

    /// Does `path` hold an outside value at offset `pos`?
    pub fn tainted(&self, path: Sym, pos: u32) -> bool {
        let Some(from) = self.taint_source(path).filter(|&p| p <= pos) else {
            return false;
        };
        match self.last_write(path, pos) {
            Some(w) if w.pos > from => self.any_tainted(w.rhs),
            _ => true,
        }
    }

    // ---- what follows a statement

    /// Visit the uses of `path` in the statements that run after `statement`: first those of the same block, then
    /// those after the enclosing blocks. Returns the one that `decide` takes.
    pub fn uses_after(
        &self,
        statement: NodeId,
        path: Sym,
        mut decide: impl FnMut(NodeId) -> Follow,
    ) -> Step<Option<NodeId>> {
        let t = &self.tree;
        let uses = self.mentions(path);
        let mut steps = 0;
        let mut n = statement;
        while n != ROOT && !uses.is_empty() {
            self.spend(1)?;
            let Some(parent) = t.parent(n) else { break };
            let kind = t.k(parent);
            if kind.is_block() {
                for s in t.after(n).filter(|&s| t.at(s).named) {
                    if matches!(t.k(s), K::PreprocElse | K::PreprocElif) {
                        break;
                    }
                    steps += 1;
                    if steps > FOLLOW_LIMIT {
                        return Ok(None);
                    }
                    let inside = t.subtree(s);
                    let first = uses.partition_point(|&u| u < inside.start);
                    for &u in uses[first..].iter().take_while(|&&u| u < inside.end) {
                        self.spend(1)?;
                        let node = t.at(u);
                        if node.in_sizeof || node.f == F::Declarator {
                            continue;
                        }
                        match decide(u) {
                            Follow::Skip => {}
                            Follow::Stop => return Ok(None),
                            Follow::Take => return Ok(Some(u)),
                        }
                    }
                    if t.at(s).exits {
                        return Ok(None);
                    }
                }
                if kind == K::Case {
                    return Ok(None);
                }
            } else if kind.is_loop() {
                // The next iteration usually assigns again: do not guess.
                return Ok(None);
            }
            n = parent;
        }
        Ok(None)
    }

    /// The first use of `path` after `statement`.
    pub fn next_use(&self, statement: NodeId, path: Sym) -> Step<Option<NodeId>> {
        self.uses_after(statement, path, |_| Follow::Take)
    }

    /// Was the `while` at `n` written as a loop macro? Those assign their first argument.
    fn is_loop_macro(&self, n: NodeId) -> bool {
        let at = self.tree.at(n).s as usize;
        self.tree.k(n) == K::While && !self.file.raw[at..].starts_with(b"while")
    }

    pub fn use_kind(&self, n: NodeId) -> Use {
        let t = &self.tree;
        let mut x = n;
        let Some(mut p) = t.parent(n) else {
            return Use::Other;
        };
        while matches!(t.k(p), K::Paren | K::Cast) {
            x = p;
            let Some(up) = t.parent(p) else {
                return Use::Other;
            };
            p = up;
            if self.is_loop_macro(p) {
                return Use::Assigned;
            }
        }
        if t.k(p) == K::Comma {
            // FOREACH(var, ...) sets var first.
            let mut q = p;
            while let Some(up) = t
                .parent(q)
                .filter(|&u| matches!(t.k(u), K::Comma | K::Paren))
            {
                q = up;
            }
            let in_macro = t.parent(q).is_some_and(|w| self.is_loop_macro(w));
            if in_macro && t.at(x).s <= t.at(q).s + 1 {
                return Use::Assigned;
            }
        }
        match (t.k(p), t.at(x).f) {
            (K::Assignment, F::Left) | (K::InitDeclarator, F::Declarator) => Use::Assigned,
            (K::Field, F::Argument) if t.operator(p) == K::Arrow => Use::Dereferenced,
            (K::Pointer, _) if t.first_kid(p).is_some_and(|o| t.k(o) == K::Amp) => {
                Use::AddressTaken
            }
            (K::Pointer, _) | (K::Subscript, F::Argument) => Use::Dereferenced,
            (K::ArgumentList, _) => match t.parent(p) {
                Some(call) if self.callee_at(call).non_use => Use::Other,
                _ => Use::Argument,
            },
            (K::Binary | K::Unary | K::If | K::While, _) => Use::Tested,
            _ => Use::Other,
        }
    }

    // ---- small shared questions

    /// The variable that receives the result of the call `n`, through casts.
    pub fn result_variable(&self, n: NodeId) -> Option<Sym> {
        let p = self.tree.use_site(n)?;
        match self.tree.k(p) {
            K::Assignment => self.tree.field(p, F::Left).map(|l| self.sym(l)),
            K::InitDeclarator => {
                let d = self.text(self.tree.field(p, F::Declarator)?);
                let stars = d.raw.iter().take_while(|&&c| c == b'*').count();
                Some(self.intern(&d.raw[stars..]))
            }
            _ => None,
        }
    }
}
