//! One function: its tree, and an index of its calls, assignments, comparisons and declarations.

use super::file::{Callee, File};
use super::rules::Check;
use super::text;
use super::tree::{self, CalleeFacts, Expression, NodeId, Tree, F, K, ROOT};
use super::words::{self, Sym, Word, Words};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

/// The function took more work than any real one: its remaining checks are skipped.
#[derive(Debug)]
pub struct OverBudget;

pub type Step<T = ()> = Result<T, OverBudget>;

/// Steps the checks may take per function. No function of the FreeBSD kernel takes 200,000.
const BUDGET: u64 = 50_000_000;

/// Longest function expression that is looked up in the rules. Call chains nest, so their text is quadratic.
const CALLEE_LIMIT: usize = 256;

pub struct Call<'r> {
    pub pos: u32,
    pub node: NodeId,
    /// The name called, or `->field` for a call through a pointer.
    pub name: Sym,
    pub callee: Rc<Callee<'r>>,
    args: Range<u32>,
}

pub struct Assign {
    pub pos: u32,
    pub lhs: Sym,
    pub rhs: NodeId,
    pub node: NodeId,
    /// `=`, not `+=` and the like.
    pub plain: bool,
}

pub struct Compare {
    pub pos: u32,
    pub op: K,
    pub left: NodeId,
    pub right: NodeId,
    pub node: NodeId,
}

pub struct Local {
    ty: NodeId,
    pub pointer: bool,
    pub array: bool,
    /// Has an initialiser, or is static and so starts as zero.
    pub initialised: bool,
}

pub struct Func<'f, 'r> {
    pub file: &'f File<'r>,
    pub tree: Tree,
    pub body: NodeId,
    pub name: Vec<u8>,
    pub calls: Vec<Call<'r>>,
    args: Vec<NodeId>,
    pub assigns: Vec<Assign>,
    pub compares: Vec<Compare>,
    pub locals: HashMap<Sym, Local>,
    pub loops: Vec<NodeId>,
    pub returns: Vec<NodeId>,
    pub subscripts: Vec<NodeId>,
    /// Each parameter as written.
    pub params: Vec<Vec<u8>>,
    /// Parameter name to its declaration.
    pub param_types: HashMap<Sym, Word>,
    /// (field, value) of assignments that may install a handler.
    pub fn_pointers: Vec<(Vec<u8>, Vec<u8>)>,
    /// Lines on which each check fired, in the order found.
    pub found: Vec<(Check, u32)>,
    found_set: HashSet<(Check, u32)>,
    /// Checks that point at a particular call.
    pub at_call: HashMap<NodeId, Vec<Check>>,
    pub(super) bounds: OnceCell<super::flow::Bounds>,
    pub(super) bound_memo: RefCell<HashMap<(Sym, u32, u8), super::flow::Bound>>,
    pub(super) taint: super::flow::Taint,
    words: RefCell<Words>,
    syms: Vec<Cell<Sym>>,
    atoms: RefCell<HashMap<NodeId, Rc<[Sym]>>>,
    mentions: OnceCell<HashMap<Sym, Vec<NodeId>>>,
    writes: OnceCell<HashMap<Sym, Vec<u32>>>,
    budget: Cell<u64>,
}

const UNSET: Sym = Sym::MAX;

impl<'f, 'r> Func<'f, 'r> {
    pub fn new(file: &'f File<'r>, mut tree: Tree, name: Vec<u8>) -> Self {
        tree.derive(file.raw, |function| {
            let c = callee_of(file, tree::slice(file.raw, function));
            CalleeFacts {
                noreturn: c.noreturn,
                assertion: c
                    .rule
                    .is_some_and(|r| r.roles.any(super::rules::Roles::ASSERT)),
                transparent: c.transparent,
            }
        });
        let syms = vec![Cell::new(UNSET); tree.nodes.len()];
        let mut f = Self {
            file,
            body: tree.field(ROOT, F::Body).unwrap_or(ROOT),
            tree,
            name,
            calls: Vec::new(),
            args: Vec::new(),
            assigns: Vec::new(),
            compares: Vec::new(),
            locals: HashMap::new(),
            loops: Vec::new(),
            returns: Vec::new(),
            subscripts: Vec::new(),
            params: Vec::new(),
            param_types: HashMap::new(),
            fn_pointers: Vec::new(),
            found: Vec::new(),
            found_set: HashSet::new(),
            at_call: HashMap::new(),
            bounds: OnceCell::new(),
            bound_memo: RefCell::default(),
            taint: Default::default(),
            words: RefCell::default(),
            syms,
            atoms: RefCell::default(),
            mentions: OnceCell::new(),
            writes: OnceCell::new(),
            budget: Cell::new(BUDGET),
        };
        f.index_body();
        f.index_params();
        f
    }

    // ---- budget

    pub fn spend(&self, steps: usize) -> Step {
        let left = self.budget.get().saturating_sub(steps as u64 + 1);
        self.budget.set(left);
        if left == 0 {
            Err(OverBudget)
        } else {
            Ok(())
        }
    }

    pub fn over_budget(&self) -> bool {
        self.budget.get() == 0
    }

    // ---- text

    /// The source of a node as written.
    pub fn source(&self, n: NodeId) -> &'f [u8] {
        tree::slice(self.file.raw, self.tree.at(n))
    }

    pub fn intern(&self, text: &[u8]) -> Sym {
        match self.words.borrow_mut().intern(text) {
            Some(s) => s,
            None => {
                self.budget.set(0);
                0
            }
        }
    }

    /// The symbol for `text` if the function mentions it.
    pub fn find(&self, text: &[u8]) -> Option<Sym> {
        self.words.borrow().find(text)
    }

    pub fn word(&self, s: Sym) -> Word {
        self.words.borrow().get(s).clone()
    }

    /// The source of a node without white space.
    pub fn sym(&self, n: NodeId) -> Sym {
        let cell = &self.syms[n as usize];
        if cell.get() == UNSET {
            cell.set(self.intern(&words::squeeze(self.source(n))));
        }
        cell.get()
    }

    pub fn text(&self, n: NodeId) -> Word {
        self.word(self.sym(n))
    }

    /// The source of a node on one line.
    pub fn show(&self, n: NodeId) -> Vec<u8> {
        text::collapse_capped(self.source(n), 200)
    }

    pub fn root_of(&self, path: Sym) -> Sym {
        let w = self.word(path);
        let r = words::root(&w.raw);
        if r.len() == w.raw.len() {
            path
        } else {
            self.intern(r)
        }
    }

    pub fn is_param(&self, s: Sym) -> bool {
        self.param_types.contains_key(&s)
    }

    pub fn local_type(&self, l: &Local) -> Vec<u8> {
        self.show(l.ty)
    }

    // ---- structure

    pub fn args(&self, c: &Call) -> &[NodeId] {
        &self.args[c.args.start as usize..c.args.end as usize]
    }

    /// What the rules say about the function expression of a call or argument list.
    pub fn callee_at(&self, call: NodeId) -> Rc<Callee<'r>> {
        match self.tree.field(call, F::Function) {
            Some(f) => callee_of(self.file, self.source(f)),
            None => Rc::default(),
        }
    }

    /// Calls whose offset is in `range`.
    pub fn calls_in(&self, range: Range<u32>) -> &[Call<'r>] {
        let from = self.calls.partition_point(|c| c.pos < range.start);
        let to = self.calls.partition_point(|c| c.pos < range.end);
        &self.calls[from..to.max(from)]
    }

    /// Every use of an identifier or member path, in source order.
    pub fn mentions(&self, path: Sym) -> &[NodeId] {
        let all = self.mentions.get_or_init(|| {
            let mut m: HashMap<Sym, Vec<NodeId>> = HashMap::new();
            for n in 0..self.tree.len() {
                if matches!(self.tree.k(n), K::Identifier | K::Field) {
                    m.entry(self.sym(n)).or_default().push(n);
                }
            }
            m
        });
        all.get(&path).map_or(&[], Vec::as_slice)
    }

    /// Indices of the assignments to `lhs`, by offset.
    pub fn writes(&self, lhs: Sym) -> &[u32] {
        let all = self.writes.get_or_init(|| {
            let mut m: HashMap<Sym, Vec<u32>> = HashMap::new();
            for (i, a) in self.assigns.iter().enumerate() {
                m.entry(a.lhs).or_default().push(i as u32);
            }
            for v in m.values_mut() {
                v.sort_by_key(|&i| self.assigns[i as usize].pos);
            }
            m
        });
        all.get(&lhs).map_or(&[], Vec::as_slice)
    }

    /// The last plain assignment to `lhs` before `pos`.
    pub fn last_write(&self, lhs: Sym, pos: u32) -> Option<&Assign> {
        let all = self.writes(lhs);
        let before = &all[..all.partition_point(|&i| self.assigns[i as usize].pos < pos)];
        let plain = before
            .iter()
            .rev()
            .map(|&i| &self.assigns[i as usize])
            .filter(|a| a.plain);
        let mut last: Option<&Assign> = None;
        for a in plain {
            if last.is_some_and(|l| l.pos != a.pos) {
                break;
            }
            last = Some(a);
        }
        last
    }

    /// The variable paths an integer expression depends on. `sizeof`, constants and bounded parts are left out.
    pub fn atoms(&self, n: NodeId) -> Rc<[Sym]> {
        if !self.tree.at(n).has_atoms || self.over_budget() {
            return Rc::default();
        }
        if let Some(a) = self.atoms.borrow().get(&n) {
            return Rc::clone(a);
        }
        let mut out = Vec::new();
        let mut todo = vec![n];
        while let Some(x) = todo.pop() {
            // Exhaustion shows in the budget itself, which every caller checks.
            let _ = self.spend(1);
            if !self.tree.at(x).has_atoms {
                continue;
            }
            match self.tree.expression(x) {
                Expression::Constant => {}
                Expression::Name => out.push(self.sym(x)),
                Expression::Path => {
                    let w = self.text(x);
                    out.push(self.intern(&words::drop_indices(&w.raw)));
                }
                Expression::Assigned => todo.extend(self.tree.field(x, F::Right)),
                Expression::Call => todo.extend(self.tree.field(x, F::Arguments)),
                Expression::Masked | Expression::Parts => {
                    let from = todo.len();
                    todo.extend(self.tree.named_kids(x));
                    todo[from..].reverse();
                }
            }
        }
        let out: Rc<[Sym]> = out.into();
        self.atoms.borrow_mut().insert(n, Rc::clone(&out));
        out
    }

    // ---- results

    /// Record that `check` fired at node `at`; `call` is the call it is about.
    pub fn report(&mut self, check: Check, at: NodeId, call: Option<NodeId>) {
        if self.file.rules.feature(check).is_none() {
            return;
        }
        let line = self.file.line(self.tree.at(at).s);
        if self.found_set.insert((check, line)) {
            self.found.push((check, line));
        }
        if let Some(c) = call {
            let checks = self.at_call.entry(c).or_default();
            if !checks.contains(&check) {
                checks.push(check);
            }
        }
    }

    // ---- index

    fn index_body(&mut self) {
        let body = self.tree.at(self.body).s;
        for n in 0..self.tree.len() {
            match self.tree.k(n) {
                K::Call => self.index_call(n, body),
                K::Assignment => self.index_assignment(n),
                K::Binary => {
                    let op = self.tree.operator(n);
                    let sides = (self.tree.field(n, F::Left), self.tree.field(n, F::Right));
                    if let (true, (Some(left), Some(right))) =
                        (op.is_relation() || op.is_equality(), sides)
                    {
                        self.compares.push(Compare {
                            pos: self.tree.at(n).s,
                            op,
                            left,
                            right,
                            node: n,
                        });
                    }
                }
                K::Declaration if self.tree.at(n).s >= body => self.index_declaration(n),
                k if k.is_loop() => self.loops.push(n),
                K::Return => self.returns.push(n),
                K::Subscript => self.subscripts.push(n),
                _ => {}
            }
        }
    }

    fn index_call(&mut self, n: NodeId, body: u32) {
        let t = &self.tree;
        let (Some(mut f), Some(list)) = (t.field(n, F::Function), t.field(n, F::Arguments)) else {
            return;
        };
        while t.k(f) == K::Paren && t.kids(f).count() == 3 {
            f = t.kids(f).nth(1).unwrap_or(f);
        }
        let name = match t.k(f) {
            K::Identifier => self.source(f).to_vec(),
            K::Field => match t.field(f, F::Field) {
                Some(x) => [b"->", self.source(x)].concat(),
                None => return,
            },
            _ => return,
        };
        if name.is_empty() || t.at(n).s < body {
            return;
        }
        let from = self.args.len() as u32;
        self.args.extend(t.named_kids(list));
        self.calls.push(Call {
            pos: self.tree.at(n).s,
            node: n,
            name: self.intern(&name),
            callee: self.file.callee(&name),
            args: from..self.args.len() as u32,
        });
    }

    fn index_assignment(&mut self, n: NodeId) {
        let t = &self.tree;
        let (Some(left), Some(right)) = (t.field(n, F::Left), t.field(n, F::Right)) else {
            return;
        };
        let plain = t
            .field(n, F::Operator)
            .is_none_or(|o| self.source(o) == b"=");
        if t.k(left) == K::Field && matches!(t.k(right), K::Identifier | K::Pointer) {
            if let Some(x) = t.field(left, F::Field) {
                let value = self.text(right);
                let skip = value.raw.iter().take_while(|&&c| c == b'&').count();
                self.fn_pointers
                    .push((self.source(x).to_vec(), value.raw[skip..].to_vec()));
            }
        }
        let lhs = self.sym(left);
        self.assigns.push(Assign {
            pos: self.tree.at(n).s,
            lhs,
            rhs: right,
            node: n,
            plain,
        });
    }

    fn index_declaration(&mut self, n: NodeId) {
        let t = &self.tree;
        let Some(ty) = t.field(n, F::Type) else {
            return;
        };
        let is_static = t
            .kids(n)
            .any(|c| t.k(c) == K::StorageClass && self.source(c) == b"static");
        for d in t.kids(n).filter(|&c| t.at(c).f == F::Declarator) {
            let (init, mut q) = match t.k(d) {
                K::InitDeclarator => (t.field(d, F::Value), t.field(d, F::Declarator)),
                _ => (None, Some(d)),
            };
            let (mut pointer, mut array) = (false, false);
            while let Some(x) = q.filter(|&x| t.k(x) != K::Identifier) {
                match t.k(x) {
                    K::PointerDeclarator | K::FunctionDeclarator => pointer = true,
                    K::ArrayDeclarator => array = true,
                    _ => {}
                }
                q = t.inner_declarator(x, true);
            }
            let Some(name) = q.map(|q| self.intern(self.source(q))) else {
                continue;
            };
            let initialised = init.is_some() || is_static;
            self.locals.insert(
                name,
                Local {
                    ty,
                    pointer,
                    array,
                    initialised,
                },
            );
            if let Some(rhs) = init {
                self.assigns.push(Assign {
                    pos: t.at(d).s,
                    lhs: name,
                    rhs,
                    node: d,
                    plain: true,
                });
            }
        }
    }

    fn index_params(&mut self) {
        let t = &self.tree;
        let mut d = t.field(ROOT, F::Declarator);
        while let Some(x) = d.filter(|&x| t.k(x) != K::FunctionDeclarator) {
            d = t.inner_declarator(x, false);
        }
        let Some(list) = d.and_then(|d| t.field(d, F::Parameters)) else {
            return;
        };
        let mut types: HashMap<Sym, Vec<u8>> = HashMap::new();
        for p in t.kids(list) {
            let name = match t.k(p) {
                K::ParameterDeclaration => self.declared_name(p),
                K::Identifier => Some(p),
                K::VariadicParameter => None,
                _ => continue,
            };
            let shown = self.show(p);
            if let Some(name) = name.map(|n| self.source(n)).filter(|s| !s.is_empty()) {
                types.insert(self.intern(name), shown.clone());
            }
            self.params.push(shown);
        }
        // Old-style definitions declare the types between the list and the body.
        let body = t.at(self.body).s;
        for d in t
            .kids(ROOT)
            .filter(|&c| t.k(c) == K::Declaration && t.at(c).s < body)
        {
            for y in t.subtree(d).filter(|&y| t.k(y) == K::Identifier) {
                if let Some(ty) = self.find(self.source(y)).and_then(|s| types.get_mut(&s)) {
                    *ty = self.show(d);
                }
            }
        }
        self.param_types = types
            .into_iter()
            .map(|(name, ty)| (name, Word::new(&ty)))
            .collect();
    }

    fn declared_name(&self, n: NodeId) -> Option<NodeId> {
        let mut d = self.tree.field(n, F::Declarator);
        while let Some(x) = d {
            if matches!(
                self.tree.k(x),
                K::Identifier | K::FieldIdentifier | K::TypeIdentifier
            ) {
                return Some(x);
            }
            d = self.tree.inner_declarator(x, true);
        }
        None
    }
}

/// Facts for a function expression; only names and short member paths are looked up.
fn callee_of<'r>(file: &File<'r>, source: &[u8]) -> Rc<Callee<'r>> {
    if source.len() > CALLEE_LIMIT {
        Rc::default()
    } else {
        file.callee(source)
    }
}
