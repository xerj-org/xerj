//! The structural checks. Each one points at code worth reading; none proves a bug.

use super::flow::{Bound, Follow, Use};
use super::func::{Call, Func, Step};
use super::pattern::Pat;
use super::rules::{Check, Roles};
use super::text;
use super::tree::{NodeId, F, K, ROOT};
use super::words::{self, Sym};
use memchr::memmem;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// A memory allocation and the text of everything its size is computed from.
struct Allocation {
    pos: u32,
    size: Vec<u8>,
}

/// A variable that points into packet buffers: where it was set, and to which buffer.
type BufferPointer = (Sym, Vec<(u32, Vec<u8>)>);

/// One lock or unlock statement.
#[derive(Clone)]
struct LockOp {
    pos: u32,
    node: NodeId,
    call: usize,
    is_lock: bool,
    key: LockKey,
}

#[derive(Clone, PartialEq, Eq)]
struct LockKey {
    /// Normalised name of the lock function, or the group of a lock pair.
    name: Vec<u8>,
    /// The lock itself.
    object: Option<Sym>,
}

static SIGNED_TYPE: LazyLock<Pat> = LazyLock::new(|| {
    Pat::prefix(r"(?:const )?(?:int|short|long|int[0-9]+_t|ssize_t)\b").unwrap_or_default()
});

fn contains(text: &[u8], part: &[u8]) -> bool {
    memmem::find(text, part).is_some()
}

impl Func<'_, '_> {
    /// Run every check. Stops early on [`super::func::OverBudget`]; what was found so far stays.
    pub fn check(&mut self) -> Step {
        self.find_taint()?;
        let allocations = self.allocations()?;
        for i in 0..self.calls.len() {
            self.check_copy_lengths(i, &allocations)?;
            self.check_allocation_size(i)?;
            self.check_signed_length(i)?;
            self.check_ignored_result(i);
            self.check_fixed_buffer(i);
        }
        self.check_exports()?;
        self.check_frees()?;
        self.check_double_fetch()?;
        self.check_locks()?;
        self.check_loops()?;
        self.check_indices()?;
        self.check_buffers()?;
        self.check_nullable_allocations()?;
        self.check_references()?;
        self.check_privilege();
        Ok(())
    }

    fn arg(&self, call: usize, index: Option<usize>) -> Option<NodeId> {
        self.args(&self.calls[call]).get(index?).copied()
    }

    fn any_arg_matches(&self, call: usize, p: &Pat) -> bool {
        self.args(&self.calls[call])
            .iter()
            .any(|&a| p.is_match(self.text(a).seen()))
    }

    // ---- lengths

    fn allocations(&self) -> Step<Vec<Allocation>> {
        // Only a length check asks for them.
        let copies = |r: Roles| r.any(Roles::COPYIN_LEN) || r.any(Roles::COPY_LEN);
        if !self
            .calls
            .iter()
            .any(|c| c.callee.rule.is_some_and(|r| copies(r.roles)))
        {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for (i, c) in self.calls.iter().enumerate() {
            let args = self.args(c);
            let text = |a: NodeId| self.text(a).raw;
            let rule = c.callee.rule;
            let of = |role, index: Option<usize>| rule.and_then(|r| r.arg_for(role, index));
            let size = if let Some(a) =
                self.arg(i, of(Roles::ALLOC_SIZE, rule.and_then(|r| r.size_arg)))
            {
                text(a).to_vec()
            } else if rule.is_some_and(|r| r.roles.any(Roles::ALLOC_ARRAY)) && args.len() > 1 {
                [&*text(args[0]), &*text(args[1])].join(&b'*')
            } else if let Some(a) = self.arg(i, of(Roles::ALLOC_ITEM, rule.and_then(|r| r.obj_arg)))
            {
                text(a).to_vec()
            } else if c.callee.alloc_like {
                args.iter()
                    .map(|&a| text(a))
                    .collect::<Vec<_>>()
                    .join(&b',')
            } else {
                continue;
            };
            // Follow one assignment: n = len + 1; malloc(n).
            let mut sources = Vec::new();
            for a in self.assigns.iter().rev() {
                self.spend(size.len() / 64)?;
                if a.pos < c.pos && a.rhs != c.node && contains(&size, &self.word(a.lhs).raw) {
                    sources.push(text(a.rhs));
                    if sources.len() == 3 {
                        break;
                    }
                }
            }
            let mut size = size;
            for s in sources.iter().rev() {
                size.push(b',');
                size.extend_from_slice(s);
            }
            out.push(Allocation { pos: c.pos, size });
        }
        Ok(out)
    }

    /// Was memory allocated before `pos` with a size that mentions any of `parts`?
    fn sized_for(&self, all: &[Allocation], pos: u32, parts: &[Sym]) -> Step<bool> {
        for a in all.iter().take_while(|a| a.pos < pos) {
            self.spend(a.size.len() / 64 + parts.len())?;
            if parts.iter().any(|&p| contains(&a.size, &self.word(p).raw)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Reached through a parameter, or a member of something.
    fn is_external(&self, path: Sym) -> bool {
        let text = self.word(path).raw;
        self.is_param(path)
            || self.is_param(self.root_of(path))
            || text.contains(&b'.')
            || contains(&text, b"->")
    }

    fn check_copy_lengths(&mut self, i: usize, allocations: &[Allocation]) -> Step {
        let Some(rule) = self.calls[i].callee.rule else {
            return Ok(());
        };
        let (pos, node) = (self.calls[i].pos, self.calls[i].node);
        if let Some(len) = self.arg(i, rule.copyin_len()) {
            let atoms = self.atoms(len);
            let mut all_open = !atoms.is_empty();
            for &a in atoms.iter() {
                all_open = all_open
                    && self.unbounded(a, pos)?
                    && (self.tainted(a, pos) || self.is_external(a));
            }
            if all_open {
                let dst = self.arg(i, rule.kernel_arg).map(|d| self.sym(d));
                // A wrapper that passes its own arguments on leaves the check to its callers.
                let wrapper = atoms.iter().all(|&a| self.is_param(a))
                    && dst.is_some_and(|d| self.is_param(d));
                let mut parts = atoms.to_vec();
                parts.push(self.sym(len));
                let paired = match dst {
                    Some(d) => self.assigned_with(d, pos, &atoms)?,
                    None => false,
                };
                if !wrapper && !paired && !self.sized_for(allocations, pos, &parts)? {
                    self.report(Check::CopyLenUnbounded, node, Some(node));
                }
            }
        }
        if let Some(len) = self.arg(i, rule.copy_len()) {
            let atoms = self.atoms(len);
            let mut open = Vec::new();
            let mut asserted = false;
            for &a in atoms.iter() {
                let bound = self.bound(a, pos)?;
                asserted |= bound == Bound::Assertion;
                if bound == Bound::None && self.tainted(a, pos) {
                    open.push(a);
                }
            }
            if !open.is_empty() && !self.sized_for(allocations, pos, &open)? {
                self.report(Check::CopyLenTainted, node, Some(node));
            }
            if asserted {
                self.report(Check::AssertOnlyBound, node, Some(node));
            }
        }
        Ok(())
    }

    /// Was the destination handed out together with the length? Then its size cannot be told here.
    fn assigned_with(&self, dst: Sym, pos: u32, atoms: &[Sym]) -> Step<bool> {
        for &i in self.writes(dst) {
            let w = &self.assigns[i as usize];
            let rhs = self.text(w.rhs).raw;
            self.spend(rhs.len() / 64 + atoms.len())?;
            if w.pos < pos && atoms.iter().any(|&a| contains(&rhs, &self.word(a).raw)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn check_allocation_size(&mut self, i: usize) -> Step {
        let rule = self.calls[i].callee.rule;
        let Some(size) = self.arg(i, rule.and_then(|r| r.alloc_size())) else {
            return Ok(());
        };
        let (pos, node) = (self.calls[i].pos, self.calls[i].node);
        'products: for m in self.tree.subtree(size) {
            self.spend(1)?;
            if self.tree.k(m) != K::Binary || self.tree.operator(m) != K::Star {
                continue;
            }
            for &a in self.atoms(m).iter() {
                if (self.is_param(a) || self.tainted(a, pos)) && self.unbounded(a, pos)? {
                    self.report(Check::AllocMulUnbounded, node, Some(node));
                    break 'products;
                }
            }
        }
        for &a in self.atoms(size).iter() {
            if self.tainted(a, pos) && self.unbounded(a, pos)? {
                self.report(Check::AllocSizeTainted, node, Some(node));
                break;
            }
        }
        Ok(())
    }

    /// A signed length compared only with an upper limit: a negative value passes.
    fn check_signed_length(&mut self, i: usize) -> Step {
        let Some(rule) = self.calls[i].callee.rule else {
            return Ok(());
        };
        let index = rule.copyin_len().or(rule.copy_len()).or(rule.alloc_size());
        let (pos, node) = (self.calls[i].pos, self.calls[i].node);
        let Some(mut x) = self.arg(i, index) else {
            return Ok(());
        };
        while self.tree.k(x) == K::Paren {
            match self.tree.kids(x).nth(1) {
                Some(inner) => x = inner,
                None => return Ok(()),
            }
        }
        if self.tree.k(x) != K::Identifier {
            return Ok(());
        }
        let v = self.sym(x);
        let ty = match (self.param_types.get(&v), self.locals.get(&v)) {
            (Some(t), _) => t.seen().to_owned(),
            (None, Some(l)) if !l.pointer && !l.array => {
                text::seen(&self.local_type(l)).into_owned()
            }
            _ => return Ok(()),
        };
        if !SIGNED_TYPE.is_match(&ty) || ty.contains('*') || !self.tainted(v, pos) {
            return Ok(());
        }
        let mut upper = false;
        for c in self.compares.iter().take_while(|c| c.pos < pos) {
            self.spend(1)?;
            let (left, right) = (self.sym(c.left), self.sym(c.right));
            if self.tree.at(c.node).in_assert || (v != left && v != right) {
                continue;
            }
            let on_left = v == left;
            let (other, other_node) = if on_left {
                (right, c.right)
            } else {
                (left, c.left)
            };
            let sides = [self.word(left).raw, self.word(right).raw].concat();
            let other = self.word(other).raw;
            let casts: [&[u8]; 3] = [b"(unsigned", b"(u_int", b"(size_t"];
            let converted =
                contains(&other, b"sizeof") || casts.iter().any(|c| contains(&sides, c));
            // Zero, an unsigned comparison or a lower limit all rule negative values out.
            let lower = on_left && matches!(c.op, K::Lt | K::Le)
                || v == right && matches!(c.op, K::Gt | K::Ge);
            if matches!(&*other, b"0" | b"1") || converted || c.op.is_equality() || lower {
                return Ok(());
            }
            if self
                .atoms(other_node)
                .iter()
                .any(|&a| self.tainted(a, c.pos))
            {
                return Ok(());
            }
            upper = true;
        }
        if upper {
            self.report(Check::SignedLen, node, Some(node));
        }
        Ok(())
    }

    fn check_ignored_result(&mut self, i: usize) {
        let c = &self.calls[i];
        let node = c.node;
        let must = c
            .callee
            .rule
            .is_some_and(|r| r.roles.any(Roles::MUST_CHECK));
        if must && self.tree.parent_kind(node) == K::ExpressionStatement {
            self.report(Check::ResultIgnored, node, Some(node));
        }
    }

    /// `strcpy` and `sprintf("%s")` into an array of this function.
    fn check_fixed_buffer(&mut self, i: usize) {
        let c = &self.calls[i];
        let node = c.node;
        let has = |role| c.callee.rule.is_some_and(|r| r.roles.any(role));
        let (copies, formats) = (has(Roles::UNBOUNDED_STR), has(Roles::UNBOUNDED_FMT));
        let &[dst, src, ..] = self.args(c) else {
            return;
        };
        if !(copies || formats) || self.tree.k(dst) != K::Identifier {
            return;
        }
        if !self.locals.get(&self.sym(dst)).is_some_and(|l| l.array) {
            return;
        }
        let source = self.text(src).raw;
        let literal = matches!(self.tree.k(src), K::StringLiteral | K::ConcatenatedString);
        let copies = copies && !literal && !text::is_caps(&source);
        let formats = formats && (contains(&source, b"%s") || contains(&source, b"%-s"));
        if copies || formats {
            self.report(Check::UnboundedStrToFixed, node, Some(node));
        }
    }

    // ---- data that leaves the kernel

    /// Objects copied out although nothing has initialised all of their bytes.
    fn check_exports(&mut self) -> Step {
        for i in 0..self.calls.len() {
            let rule = self.calls[i].callee.rule;
            let index = rule.and_then(|r| r.arg_for(Roles::COPYOUT_SRC, r.src_arg));
            let Some(src) = self.arg(i, index) else {
                continue;
            };
            let (pos, node) = (self.calls[i].pos, self.calls[i].node);
            let src = self.text(self.tree.strip_casts(src)).raw;
            if let Some(v) = src.strip_prefix(b"&").filter(|v| text::all_word(v)) {
                if self.is_padded_local(v) && !self.filled(v, 0..pos, false)? {
                    self.report(Check::StackUnzeroedExport, node, Some(node));
                }
            } else if words::is_path(&src) && self.holds_unzeroed_heap(&src, i)? {
                self.report(Check::HeapUnzeroedExport, node, Some(node));
            }
        }
        Ok(())
    }

    /// An uninitialised local struct that may have padding.
    fn is_padded_local(&self, v: &[u8]) -> bool {
        let Some(l) = self.find(v).and_then(|s| self.locals.get(&s)) else {
            return false;
        };
        if l.pointer || l.array || l.initialised {
            return false;
        }
        let ty = self.local_type(l);
        let bare = ty.strip_prefix(b"const ").unwrap_or(&ty);
        let is_aggregate = bare.starts_with(b"struct ") || bare.starts_with(b"union ");
        is_aggregate && !self.file.rules.no_padding.is_match(&text::seen(&ty))
    }

    fn holds_unzeroed_heap(&self, object: &[u8], export: usize) -> Step<bool> {
        let flags = &self.file.rules.flags;
        let (pos, node) = (self.calls[export].pos, self.calls[export].node);
        let Some(target) = self.find(object) else {
            return Ok(false);
        };
        for c in self.calls.iter().take_while(|c| c.pos < pos) {
            self.spend(1)?;
            let Some(rule) = c.callee.rule.filter(|r| r.roles.any(Roles::ALLOC)) else {
                continue;
            };
            if self.result_variable(c.node) != Some(target)
                || flags.zero.is_match(self.text(c.node).seen())
                || !self.tree.reaches(c.node, node)
            {
                continue;
            }
            let args = self.args(c);
            let flag = rule.flags_arg.map_or(args.last(), |k| args.get(k));
            // Flags held in a variable say nothing.
            let literal = flag.is_some_and(|&f| flags.literal.is_match(self.text(f).seen()));
            if literal && !self.filled(object, c.pos..pos, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Is the object `v` wholly initialised, or handed to something that may fill it, within `range`? With `pointer`,
    /// `v` is a pointer to the object.
    fn filled(&self, v: &[u8], range: std::ops::Range<u32>, pointer: bool) -> Step<bool> {
        let address = [b"&", v].concat();
        let object = if pointer { v } else { &address };
        // Compare with a prefix and one more character without building each string.
        let follows = |t: &[u8], head: &[u8], next: &[u8]| {
            t.strip_prefix(head).is_some_and(|r| r.starts_with(next))
        };
        for c in &self.calls {
            if c.pos >= range.end || c.pos <= range.start {
                continue;
            }
            self.spend(1)?;
            let reads = c.callee.rule.is_some_and(|r| {
                r.arg_for(Roles::COPYOUT_SRC, r.src_arg).is_some()
                    || r.arg_for(Roles::FREE, r.obj_arg).is_some()
                    || r.roles.any(Roles::ASSERT)
            });
            if reads {
                continue;
            }
            let in_loop = pointer && self.tree.enclosing_loop(c.node).is_some();
            for &a in self.args(c) {
                let text = self.text(a).raw;
                let t = words::after_casts(&text, true);
                if t == object || follows(t, object, b"+") || t == address || (!pointer && t == v) {
                    return Ok(true);
                }
                if !pointer && follows(t, &address, b".") {
                    return Ok(true);
                }
                let member = |head: &[u8]| follows(t, head, b"[") || follows(t, head, b"->");
                if in_loop && (member(&address) || member(v)) {
                    return Ok(true);
                }
            }
        }
        let whole = [b"*", v].concat();
        for w in &self.assigns {
            if w.pos >= range.end || w.pos <= range.start {
                continue;
            }
            self.spend(1)?;
            let lhs = self.word(w.lhs).raw;
            if *lhs == *whole || !pointer && *lhs == *v {
                return Ok(true);
            }
            // Another name for it: filled through that, cannot tell.
            let rhs = self.text(w.rhs).raw;
            let alias = *rhs == *v
                || *rhs == *address
                || follows(&rhs, &address, b"[")
                || follows(&rhs, v, b"+");
            if alias && text::all_word(&lhs) {
                return Ok(true);
            }
            if pointer && follows(&lhs, v, b"[") && self.tree.enclosing_loop(w.node).is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // ---- lifetimes

    fn check_frees(&mut self) -> Step {
        for (role, check) in [
            (Roles::FREE, Check::FreeThenUse),
            (Roles::RELEASE, Check::ReleaseThenUse),
        ] {
            for i in 0..self.calls.len() {
                let index = self.calls[i]
                    .callee
                    .rule
                    .and_then(|r| r.arg_for(role, r.obj_arg));
                if let Some(object) = self.arg(i, index) {
                    if let Some(at) = self.use_after_free(i, object, role == Roles::FREE)? {
                        let node = self.calls[i].node;
                        self.report(check, at, Some(node));
                    }
                }
            }
        }
        Ok(())
    }

    /// Where the object given to call `i` is used again although nothing has replaced it.
    fn use_after_free(&self, i: usize, object: NodeId, freed: bool) -> Step<Option<NodeId>> {
        let t = &self.tree;
        let (pos, node) = (self.calls[i].pos, self.calls[i].node);
        let object = t.strip_casts(object);
        let path = self.sym(object);
        let is_member = t.k(object) == K::Field;
        if !(is_member || t.k(object) == K::Identifier) || text::is_caps(&self.word(path).raw) {
            return Ok(None);
        }
        let mut statement = t.parent(node).unwrap_or(ROOT);
        if t.k(statement) == K::Cast {
            statement = t.parent(statement).unwrap_or(ROOT);
        }
        if t.k(statement) != K::ExpressionStatement {
            return Ok(None); // "m = m_free(m)" and friends
        }
        // For a member, the structure it belongs to: replacing that replaces the member.
        let base = is_member.then(|| self.root_of(path));
        let replaced = base.and_then(|b| {
            self.writes(b)
                .iter()
                .map(|&w| self.assigns[w as usize].pos)
                .find(|&p| p > pos)
        });
        let mut found = self.uses_after(statement, path, |u| {
            let at = t.at(u).s;
            if replaced.is_some_and(|r| at > r) {
                return Follow::Stop;
            }
            match self.use_kind(u) {
                Use::Assigned | Use::AddressTaken | Use::Tested => Follow::Stop,
                Use::Dereferenced => Follow::Take,
                Use::Argument if freed => Follow::Take,
                Use::Argument | Use::Other => Follow::Skip,
            }
        })?;
        if let (Some(u), Some(b)) = (found, base) {
            // A call that receives the structure may have replaced the member.
            let between = self.calls_in(pos + 1..t.at(u).s);
            self.spend(between.len())?;
            if between
                .iter()
                .any(|c| self.args(c).iter().any(|&a| self.sym(a) == b))
            {
                found = None;
            }
        }
        Ok(found.filter(|&u| t.reaches(node, u)))
    }

    /// The same user address read twice: the caller can change it in between.
    fn check_double_fetch(&mut self) -> Step {
        let mut seen: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        for i in 0..self.calls.len() {
            let index = self.calls[i]
                .callee
                .rule
                .and_then(|r| r.arg_for(Roles::USER_FETCH, r.user_arg));
            let Some(src) = self.arg(i, index) else {
                continue;
            };
            if self.atoms(src).is_empty() && self.tree.k(src) != K::Pointer {
                continue;
            }
            let text = self.text(src).raw;
            let text = words::after_casts(&text, true);
            let earlier = seen.entry(text.to_vec()).or_default();
            for &e in earlier.iter() {
                if self.same_address(e, i, text)? {
                    let node = self.calls[i].node;
                    self.report(Check::DoubleFetch, node, Some(node));
                    break;
                }
            }
            earlier.push(i);
        }
        Ok(())
    }

    /// Can control flow from fetch `a` to fetch `b` without anything changing the address `src`?
    fn same_address(&self, a: usize, b: usize, src: &[u8]) -> Step<bool> {
        let (first, second) = (&self.calls[a], &self.calls[b]);
        if !self.tree.reaches(first.node, second.node) {
            return Ok(false);
        }
        let root = words::root(src);
        let between = first.pos + 1..second.pos;
        for name in [root, src] {
            let writes = self.writes(self.intern(name));
            self.spend(writes.len())?;
            if writes
                .iter()
                .any(|&w| between.contains(&self.assigns[w as usize].pos))
            {
                return Ok(false);
            }
        }
        if !contains(src, b"->") && !src.contains(&b'&') {
            let of = |name: &[u8]| self.intern(&[b"&", name].concat());
            let addresses = [of(src), of(root)];
            let calls = self.calls_in(first.pos..second.pos);
            self.spend(calls.len())?;
            if calls.iter().any(|c| {
                self.args(c)
                    .iter()
                    .any(|&z| addresses.contains(&self.sym(z)))
            }) {
                return Ok(false);
            }
        }
        let uses = self.mentions(self.intern(root));
        self.spend(uses.len())?;
        let steps = |&u: &NodeId| {
            self.tree.parent_kind(u) == K::Update && between.contains(&self.tree.at(u).s)
        };
        Ok(!uses.iter().any(steps))
    }

    // ---- locks

    fn lock_op(&self, i: usize) -> Option<LockOp> {
        let c = &self.calls[i];
        let object = self.args(c).first().map(|&a| self.sym(a));
        let (is_lock, name) = match (&c.callee.lock_pair, &c.callee.lock_name) {
            (Some((is_lock, group)), _) if object.is_some() => {
                (*is_lock, group.as_bytes().to_vec())
            }
            (_, Some((is_lock, name))) => (*is_lock, name.clone()),
            _ => return None,
        };
        let is_statement = self.tree.parent_kind(c.node) == K::ExpressionStatement;
        is_statement.then_some(LockOp {
            pos: c.pos,
            node: c.node,
            call: i,
            is_lock,
            key: LockKey { name, object },
        })
    }

    fn check_locks(&mut self) -> Step {
        let ops: Vec<LockOp> = (0..self.calls.len())
            .filter_map(|i| self.lock_op(i))
            .collect();
        for (i, op) in ops.iter().enumerate().filter(|(_, o)| !o.is_lock) {
            if let Some(relock) = self.relocked(op, &ops[i + 1..])? {
                self.report(Check::DropRelock, relock, Some(op.node));
            }
        }
        for (i, op) in ops.iter().enumerate().filter(|(_, o)| o.is_lock) {
            self.spend(ops.len())?;
            // Only locks this function also releases, and only when taken unconditionally.
            let same: Vec<&LockOp> = ops.iter().filter(|o| o.key == op.key).collect();
            let released_later = ops[i + 1..].iter().any(|o| !o.is_lock && o.key == op.key);
            let statement = self.tree.at(op.node).stmt;
            if released_later && self.tree.parent(op.node) == Some(statement) {
                self.check_locked_region(op, statement, &same, &ops)?;
            }
        }
        Ok(())
    }

    /// The lock taken again on the same straight path after `op` dropped it.
    fn relocked(&self, op: &LockOp, later: &[LockOp]) -> Step<Option<NodeId>> {
        let t = &self.tree;
        for (i, next) in later.iter().enumerate() {
            if next.key != op.key {
                continue;
            }
            self.spend(i)?;
            // The relock must be unconditional from the drop: its block encloses the drop.
            let block = t.parent(t.at(next.node).stmt);
            let same_path = next.is_lock
                && t.reaches(op.node, next.node)
                && t.enclosing_loop(op.node) == t.enclosing_loop(next.node)
                && block.is_none_or(|b| t.contains(b, op.node));
            return Ok(same_path.then_some(next.node));
        }
        Ok(None)
    }

    /// Follow the statements after a lock until it is released: sleeping calls under a mutex, and error returns that
    /// keep the lock.
    fn check_locked_region(
        &mut self,
        op: &LockOp,
        statement: NodeId,
        same: &[&LockOp],
        ops: &[LockOp],
    ) -> Step {
        let held_on_entry = same.first().is_some_and(|o| !o.is_lock);
        let is_mutex = self.calls[op.call].callee.mutex;
        let block = self.tree.parent(statement);
        let siblings: Vec<NodeId> = self
            .tree
            .after(statement)
            .filter(|&s| self.tree.at(s).named)
            .collect();
        for s in siblings {
            self.spend(same.len())?;
            let span = self.tree.at(s).s..self.tree.at(s).e;
            if is_mutex {
                self.check_sleeping_calls(op, span.clone(), same)?;
            }
            let ends = same.iter().filter(|o| span.contains(&o.pos)).any(|o| {
                let at = self.tree.at(o.node).stmt;
                at == s || !o.is_lock && self.tree.parent(at) == block
            });
            if ends {
                break;
            }
            if !held_on_entry {
                self.check_locked_returns(op, s, ops)?;
            }
            if self.tree.at(s).exits {
                break;
            }
        }
        Ok(())
    }

    fn check_sleeping_calls(
        &mut self,
        lock: &LockOp,
        span: std::ops::Range<u32>,
        same: &[&LockOp],
    ) -> Step {
        let from = self.calls.partition_point(|c| c.pos < span.start);
        let to = self.calls.partition_point(|c| c.pos < span.end);
        for i in from..to {
            self.spend(1)?;
            let c = &self.calls[i];
            let Some(rule) = c.callee.rule else { continue };
            let sleeps = rule.roles.any(Roles::SLEEPS)
                || rule.roles.any(Roles::ANY_ALLOC)
                    && self.any_arg_matches(i, &self.file.rules.flags.may_sleep);
            if !sleeps || self.sleep_guarded(rule.sleep_guard.as_deref(), c.pos) {
                continue;
            }
            self.spend(same.len())?;
            let (pos, node) = (c.pos, c.node);
            let reaches = |a: NodeId| self.tree.reaches(a, node);
            let mut between = same
                .iter()
                .filter(|o| !o.is_lock && o.pos > lock.pos && o.pos < pos);
            if reaches(lock.node) && !between.any(|o| reaches(o.node)) {
                self.report(Check::SleepUnderMutex, node, Some(node));
            }
        }
        Ok(())
    }

    fn sleep_guarded(&self, guard: Option<&str>, pos: u32) -> bool {
        let guard = guard.and_then(|g| self.find(g.as_bytes()));
        guard.is_some_and(|g| {
            self.calls
                .iter()
                .take_while(|c| c.pos < pos)
                .any(|c| c.name == g)
        })
    }

    /// Error returns inside statement `s` that nothing has released the lock for.
    fn check_locked_returns(&mut self, lock: &LockOp, s: NodeId, ops: &[LockOp]) -> Step {
        let inside = self.tree.subtree(s);
        let from = self.returns.partition_point(|&r| r <= s);
        let start = self.tree.at(s).s;
        for i in from..self.returns.len() {
            let r = self.returns[i];
            if r >= inside.end {
                break;
            }
            if !self.is_error_return(r) || !self.tree.reaches(lock.node, r) {
                continue;
            }
            let (at, end) = (self.tree.at(r).s, self.tree.at(r).e);
            let between = self.calls_in(lock.pos + 1..end);
            self.spend(between.len() + ops.len())?;
            // A helper of this file, or one known to the rules, that releases the lock.
            let released = between.iter().any(|c| {
                c.callee.consumer || self.file.releases(&self.word(c.name).raw, &lock.key.name)
            });
            let unlocked = || {
                let mut before = ops
                    .iter()
                    .filter(|o| !o.is_lock && o.pos > lock.pos && o.pos < at);
                before.any(|o| self.tree.reaches(o.node, r))
            };
            // Any call in that branch that looks like it hands the lock on.
            let handed_off = || {
                let mut calls = self
                    .calls_in(start..end)
                    .iter()
                    .filter(|c| c.callee.handoff);
                calls.any(|c| self.tree.reaches(c.node, r))
            };
            if !released && !unlocked() && !handed_off() {
                self.report(Check::UnlockMissing, r, Some(lock.node));
            }
        }
        Ok(())
    }

    fn is_error_return(&self, r: NodeId) -> bool {
        let Some(value) = self.tree.named_kids(r).next() else {
            return true;
        };
        let value = self.text(value);
        self.file
            .rules
            .error_return
            .is_match(value.seen().trim_matches(['(', ')']))
    }

    // ---- values from outside

    fn check_loops(&mut self) -> Step {
        for i in 0..self.loops.len() {
            let lp = self.loops[i];
            let start = self.tree.at(lp).s;
            let word = &self.file.raw[start as usize..];
            let is_loop = [&b"for"[..], b"while", b"do"]
                .iter()
                .any(|w| word.starts_with(w) && text::is_whole_word(word, 0, w.len()));
            let Some(condition) = self.tree.field(lp, F::Condition).filter(|_| is_loop) else {
                continue;
            };
            for x in self.tree.subtree(condition) {
                self.spend(1)?;
                let op = self.tree.operator(x);
                if self.tree.k(x) != K::Binary || !(op.is_relation() || op == K::Ne) {
                    continue;
                }
                let limit = if matches!(op, K::Gt | K::Ge) {
                    F::Left
                } else {
                    F::Right
                };
                let Some(limit) = self.tree.field(x, limit) else {
                    continue;
                };
                for &a in self.atoms(limit).iter() {
                    if self.tainted(a, self.tree.at(x).s) && self.unbounded(a, start)? {
                        self.report(Check::LoopTaintedBound, lp, None);
                    }
                }
            }
        }
        Ok(())
    }

    fn check_indices(&mut self) -> Step {
        let mut asserted: HashSet<Sym> = HashSet::new();
        for i in 0..self.subscripts.len() {
            let sub = self.subscripts[i];
            let Some(index) = self.tree.field(sub, F::Index) else {
                continue;
            };
            let at = self.tree.at(sub).s;
            for &a in self.atoms(index).iter() {
                let tainted = self.tainted(a, at);
                if !tainted && !self.is_param(a) {
                    continue;
                }
                match self.bound(a, at)? {
                    Bound::Assertion if !self.tree.at(sub).in_assert && asserted.insert(a) => {
                        self.report(Check::AssertOnlyBound, sub, None);
                    }
                    Bound::None if tainted => self.report(Check::IndexTainted, sub, None),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    // ---- packet buffers

    /// Calls that can move a packet's data: pointers into it go stale, and the result can be null.
    fn check_buffers(&mut self) -> Step {
        let moves = |c: &Call| c.callee.rule.is_some_and(|r| r.roles.any(Roles::BUF_MOVE));
        let pointers = if self.calls.iter().any(moves) {
            self.buffer_pointers()
        } else {
            Vec::new()
        };
        for i in 0..self.calls.len() {
            let c = &self.calls[i];
            let node = c.node;
            let has = |role| c.callee.rule.is_some_and(|r| r.roles.any(role));
            let (moves, nullable, in_place) = (
                has(Roles::BUF_MOVE),
                has(Roles::BUF_NULLABLE),
                has(Roles::BUF_INPLACE),
            );
            let Some(&buffer) = self.args(c).first().filter(|_| moves || nullable) else {
                continue;
            };
            if nullable && !self.any_arg_matches(i, &self.file.rules.flags.may_sleep) {
                if let Some(u) = self.unchecked_result(node, buffer, in_place)? {
                    self.report(Check::BufResultUnchecked, u, Some(node));
                }
            }
            if !moves {
                continue;
            }
            let buffer = self.word(self.sym(buffer)).raw;
            for (pointer, sources) in &pointers {
                let pos = self.calls[i].pos;
                self.spend(sources.len())?;
                if sources.iter().any(|(p, of)| *p < pos && **of == *buffer) {
                    if let Some(u) = self.stale_use(i, *pointer)? {
                        self.report(Check::BufStalePtr, u, Some(node));
                    }
                }
            }
        }
        Ok(())
    }

    /// Variables set to `mtod(buffer, ...)`: each with the offsets and buffers, in source order.
    fn buffer_pointers(&self) -> Vec<BufferPointer> {
        let mut out: Vec<BufferPointer> = Vec::new();
        let mut index: HashMap<Sym, usize> = HashMap::new();
        for a in &self.assigns {
            let rhs = self.text(a.rhs).raw;
            let rhs = words::after_casts(&rhs, true);
            let word = |t: &[u8]| t.iter().take_while(|&&c| text::is_word(c)).count();
            let (function, rest) = rhs.split_at(word(rhs));
            let Some(rest) = rest.strip_prefix(b"(") else {
                continue;
            };
            let buffer = &rest[..word(rest)];
            let rule = self.file.rules.function(function);
            let is_pointer = rule.is_some_and(|r| r.roles.any(Roles::BUF_PTR));
            if is_pointer && !buffer.is_empty() && text::all_word(&self.word(a.lhs).raw) {
                let at = *index.entry(a.lhs).or_insert_with(|| {
                    out.push((a.lhs, Vec::new()));
                    out.len() - 1
                });
                out[at].1.push((a.pos, buffer.to_vec()));
            }
        }
        out
    }

    /// The first use of the result of the call `node` when it is not a null test.
    fn unchecked_result(
        &self,
        node: NodeId,
        buffer: NodeId,
        in_place: bool,
    ) -> Step<Option<NodeId>> {
        let t = &self.tree;
        let assigned = t.use_site(node).filter(|&p| t.k(p) == K::Assignment);
        let result = match assigned.and_then(|p| t.field(p, F::Left)) {
            Some(left) => self.sym(left),
            None if in_place => self.sym(buffer),
            None => return Ok(None),
        };
        if t.at(node).condition_of.is_some() {
            return Ok(None);
        }
        let statement = t.at(node).stmt;
        let end = t.at(node).e;
        let inside = t.subtree(statement);
        let uses = self.mentions(result);
        let same_statement = uses
            .iter()
            .copied()
            .find(|&u| inside.contains(&u) && t.at(u).s > end);
        let first = match same_statement {
            Some(u) => Some(u),
            None => self.next_use(statement, result)?,
        };
        let unchecked = |&u: &NodeId| matches!(self.use_kind(u), Use::Dereferenced | Use::Argument);
        Ok(first.filter(unchecked).filter(|&u| t.at(u).s > end))
    }

    /// The first use of `pointer` after call `i` moved the data it points into.
    fn stale_use(&self, i: usize, pointer: Sym) -> Step<Option<NodeId>> {
        let t = &self.tree;
        let (pos, node) = (self.calls[i].pos, self.calls[i].node);
        let found = self.uses_after(t.at(node).stmt, pointer, |u| match self.use_kind(u) {
            Use::Assigned | Use::AddressTaken => Follow::Stop,
            Use::Dereferenced | Use::Argument => Follow::Take,
            Use::Tested | Use::Other => Follow::Skip,
        })?;
        let Some(u) = found else { return Ok(None) };
        let writes: Vec<_> = self
            .writes(pointer)
            .iter()
            .map(|&w| &self.assigns[w as usize])
            .collect();
        self.spend(writes.len())?;
        let set_again = writes.iter().any(|w| w.pos > pos && w.pos < t.at(u).s);
        let set_before = writes
            .iter()
            .any(|w| w.pos < pos && t.reaches(w.node, node));
        Ok((!set_again && set_before && t.reaches(node, u)).then_some(u))
    }

    // ---- allocation results and references

    fn check_nullable_allocations(&mut self) -> Step {
        for i in 0..self.calls.len() {
            let c = &self.calls[i];
            let node = c.node;
            let allocates = c.callee.rule.is_some_and(|r| r.roles.any(Roles::ANY_ALLOC));
            if !allocates || !self.any_arg_matches(i, &self.file.rules.flags.may_fail) {
                continue;
            }
            if self.tree.at(node).condition_of.is_some() {
                continue;
            }
            let Some(v) = self.result_variable(node) else {
                continue;
            };
            let first = self.next_use(self.tree.at(node).stmt, v)?;
            if let Some(u) = first.filter(|&u| self.use_kind(u) == Use::Dereferenced) {
                self.report(Check::AllocNullUnchecked, u, Some(node));
            }
        }
        Ok(())
    }

    /// A reference taken on an object found in shared state, in a function that takes no lock.
    fn check_references(&mut self) -> Step {
        if self.calls.iter().any(|c| c.callee.lock_context) {
            return Ok(());
        }
        for i in 0..self.calls.len() {
            let c = &self.calls[i];
            let (pos, node) = (c.pos, c.node);
            let takes = c
                .callee
                .rule
                .is_some_and(|r| r.roles.any(Roles::REF_ACQUIRE));
            let Some(&counter) = self.args(c).first().filter(|_| takes) else {
                continue;
            };
            let counter = self.text(counter).raw;
            let Some(path) = counter.strip_prefix(b"&") else {
                continue;
            };
            let len = path.iter().take_while(|&&c| text::is_word(c)).count();
            if len == 0 || !path[len..].starts_with(b"->") {
                continue;
            }
            let Some(object) = self.find(&path[..len]).filter(|&o| !self.is_param(o)) else {
                continue;
            };
            let mut shared = false;
            for &w in self.writes(object) {
                let w = &self.assigns[w as usize];
                if w.pos >= pos {
                    break;
                }
                self.spend(1)?;
                let value = self.text(w.rhs);
                let computed = contains(&value.raw, b"->") || value.raw.contains(&b'(');
                let is_param = !computed && self.atoms(w.rhs).iter().any(|&a| self.is_param(a));
                if self.file.rules.fresh.is_match(value.seen()) || is_param {
                    shared = false;
                    break;
                }
                shared = true;
            }
            if shared {
                self.report(Check::RefUnlocked, node, Some(node));
            }
        }
        Ok(())
    }

    // ---- access checks

    fn check_privilege(&mut self) {
        let is_check = |c: &Call| c.callee.rule.is_some_and(|r| r.is_check);
        let checks: Vec<NodeId> = self
            .calls
            .iter()
            .filter(|c| is_check(c))
            .map(|c| c.node)
            .collect();
        for &node in &checks {
            self.report(Check::CheckPresent, node, Some(node));
        }
        if checks.is_empty() && self.looks_like_entry() {
            self.report(Check::CheckAbsent, ROOT, None);
        }
    }

    fn looks_like_entry(&self) -> bool {
        let name = text::seen(&self.name);
        let takes = |p: &Pat| self.params.iter().any(|q| p.is_match(&text::seen(q)));
        self.file
            .rules
            .entry_like
            .iter()
            .any(|(n, p)| n.is_match(&name) && takes(p))
    }
}
