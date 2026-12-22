//! A compact copy of one function's syntax tree.
//!
//! Nodes are stored in preorder without comments, so a subtree is a contiguous range and its first child is the next
//! node. Facts that the checks would otherwise find by climbing or searching (enclosing statement, loop, whether a
//! statement always leaves) are computed once for all nodes, in two passes over the array. Nothing here recurses:
//! nesting depth is limited only by memory.

use super::text;
use std::sync::LazyLock;

pub type NodeId = u32;
pub const ROOT: NodeId = 0;
const NONE: u32 = u32::MAX;

macro_rules! kinds {
    ($($name:ident $text:literal),* $(,)?) => {
        /// The node types the analysis asks about; every other type is `Other`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum K { Other, $($name),* }

        impl K {
            fn of(name: &str) -> Self {
                match name { $($text => Self::$name,)* _ => Self::Other }
            }
        }
    };
}

kinds! {
    Error "ERROR", Comment "comment",
    Identifier "identifier", FieldIdentifier "field_identifier", TypeIdentifier "type_identifier",
    PrimitiveType "primitive_type", TypeDescriptor "type_descriptor",
    StringLiteral "string_literal", ConcatenatedString "concatenated_string", CharLiteral "char_literal",
    NumberLiteral "number_literal", InitializerList "initializer_list",
    FunctionDefinition "function_definition", FunctionDeclarator "function_declarator",
    PointerDeclarator "pointer_declarator", ArrayDeclarator "array_declarator", InitDeclarator "init_declarator",
    Declaration "declaration", StorageClass "storage_class_specifier",
    ParameterList "parameter_list", ParameterDeclaration "parameter_declaration",
    VariadicParameter "variadic_parameter", ArgumentList "argument_list",
    Call "call_expression", Field "field_expression", Assignment "assignment_expression",
    Binary "binary_expression", Unary "unary_expression", Update "update_expression", Pointer "pointer_expression",
    Subscript "subscript_expression", Conditional "conditional_expression", Cast "cast_expression",
    Paren "parenthesized_expression", Comma "comma_expression",
    Sizeof "sizeof_expression", Offsetof "offsetof_expression", Alignof "alignof_expression",
    Compound "compound_statement", ExpressionStatement "expression_statement", If "if_statement",
    ElseClause "else_clause", For "for_statement", While "while_statement", Do "do_statement",
    Switch "switch_statement", Case "case_statement", Labeled "labeled_statement", Return "return_statement",
    Goto "goto_statement", Break "break_statement", Continue "continue_statement",
    TranslationUnit "translation_unit", Linkage "linkage_specification", DeclarationList "declaration_list",
    PreprocIf "preproc_if", PreprocIfdef "preproc_ifdef", PreprocElse "preproc_else", PreprocElif "preproc_elif",
    PreprocElifdef "preproc_elifdef", PreprocDef "preproc_def", PreprocFunctionDef "preproc_function_def",
    Default "default",
    Amp "&", Percent "%", Shr ">>", Star "*", Arrow "->",
    Lt "<", Gt ">", Le "<=", Ge ">=", EqEq "==", Ne "!=", AndAnd "&&", OrOr "||",
    OpenBrace "{", CloseBrace "}", Semicolon ";", CommaSign ",", OpenParen "(", CloseParen ")", Empty "",
}

impl K {
    /// Nodes whose children are statements that run one after the other.
    pub fn is_block(self) -> bool {
        matches!(
            self,
            Self::Compound
                | Self::Case
                | Self::PreprocIf
                | Self::PreprocIfdef
                | Self::PreprocElse
                | Self::PreprocElif
                | Self::TranslationUnit
                | Self::Error
        )
    }

    pub fn is_exit(self) -> bool {
        matches!(
            self,
            Self::Return | Self::Goto | Self::Break | Self::Continue
        )
    }

    pub fn is_loop(self) -> bool {
        matches!(self, Self::For | Self::While | Self::Do)
    }

    pub fn is_relation(self) -> bool {
        matches!(self, Self::Lt | Self::Gt | Self::Le | Self::Ge)
    }

    pub fn is_equality(self) -> bool {
        matches!(self, Self::EqEq | Self::Ne)
    }

    /// Text the parser splits further but the analysis reads as one token.
    fn is_opaque(self) -> bool {
        matches!(
            self,
            Self::StringLiteral | Self::CharLiteral | Self::PreprocDef | Self::PreprocFunctionDef
        )
    }
}

/// The fields the analysis asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum F {
    None,
    Other,
    Alternative,
    Argument,
    Arguments,
    Body,
    Condition,
    Consequence,
    Declarator,
    Field,
    Function,
    Index,
    Left,
    Operator,
    Parameters,
    Right,
    Type,
    Value,
}

impl F {
    fn of(name: &str) -> Self {
        match name {
            "alternative" => Self::Alternative,
            "argument" => Self::Argument,
            "arguments" => Self::Arguments,
            "body" => Self::Body,
            "condition" => Self::Condition,
            "consequence" => Self::Consequence,
            "declarator" => Self::Declarator,
            "field" => Self::Field,
            "function" => Self::Function,
            "index" => Self::Index,
            "left" => Self::Left,
            "operator" => Self::Operator,
            "parameters" => Self::Parameters,
            "right" => Self::Right,
            "type" => Self::Type,
            "value" => Self::Value,
            _ => Self::Other,
        }
    }
}

struct Grammar {
    language: tree_sitter::Language,
    kinds: Vec<KindInfo>,
    fields: Vec<F>,
}

struct KindInfo {
    name: &'static str,
    k: K,
    /// `..._statement`
    statement: bool,
    /// `...declarator...`
    declarator: bool,
    /// `preproc...`
    preproc: bool,
}

impl KindInfo {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            k: K::of(name),
            statement: name.ends_with("_statement"),
            declarator: name.contains("declarator"),
            preproc: name.starts_with("preproc"),
        }
    }
}

static GRAMMAR: LazyLock<Grammar> = LazyLock::new(|| {
    let language: tree_sitter::Language = tree_sitter_c::LANGUAGE.into();
    let name = |id| language.node_kind_for_id(id).unwrap_or("");
    let mut kinds: Vec<_> = (0..language.node_kind_count())
        .map(|id| KindInfo::new(name(id as u16)))
        .collect();
    // Error nodes have an id outside the table.
    kinds.push(KindInfo::new("ERROR"));
    let field = |id| language.field_name_for_id(id).map_or(F::None, F::of);
    let fields = (0..=language.field_count())
        .map(|id| field(id as u16))
        .collect();
    Grammar {
        language,
        kinds,
        fields,
    }
});

pub fn language() -> &'static tree_sitter::Language {
    &GRAMMAR.language
}

fn kind_index(node: &tree_sitter::Node) -> u16 {
    let errors = GRAMMAR.kinds.len() - 1;
    if node.is_error() {
        errors as u16
    } else {
        node.kind_id().min(errors as u16)
    }
}

pub fn kind_of(node: &tree_sitter::Node) -> K {
    GRAMMAR.kinds[kind_index(node) as usize].k
}

pub fn is_declarator(node: &tree_sitter::Node) -> bool {
    GRAMMAR.kinds[kind_index(node) as usize].declarator
}

pub struct Node {
    /// Byte range in the original source.
    pub s: u32,
    pub e: u32,
    pub parent: u32,
    /// One past the last node of this subtree.
    end: u32,
    kind: u16,
    pub k: K,
    pub f: F,
    pub named: bool,
    /// Control never runs past this statement.
    pub exits: bool,
    has_break: bool,
    /// An integer expression that depends on some variable.
    pub has_atoms: bool,
    /// Inside the arguments of an assertion.
    pub in_assert: bool,
    pub in_sizeof: bool,
    /// The kind of statement whose condition this node is part of.
    pub condition_of: Option<K>,
    /// The closest ancestor (or the node itself) that sits directly in a block.
    pub stmt: u32,
    /// The closest ancestor (or the node itself) that is a statement or a declaration.
    pub line_of_code: u32,
    enclosing_loop: u32,
    /// The first sibling from here on that is a statement which always leaves.
    next_exit: u32,
}

/// What the tree needs to know about the function named by a call.
#[derive(Default, Clone, Copy)]
pub struct CalleeFacts {
    pub noreturn: bool,
    pub assertion: bool,
    /// A conversion whose result is as dangerous as its argument (`ntohs`).
    pub transparent: bool,
}

pub struct Tree {
    pub nodes: Vec<Node>,
    /// The parser had to skip or invent something.
    pub has_error: bool,
}

impl Tree {
    /// Copy the subtree under `node`. Offsets move by `shift` and never go below `floor`: a function that was parsed on
    /// its own starts somewhere in the file, after a prefix that is not in it.
    pub fn new(node: tree_sitter::Node, shift: i64, floor: u32) -> Self {
        let start = |s: usize| (s as i64 + shift).max(i64::from(floor)) as u32;
        let end = |e: usize| (e as i64 + shift).max(0) as u32;
        let mut nodes: Vec<Node> = Vec::with_capacity(node.descendant_count());
        let mut has_error = false;
        let mut cursor = node.walk();
        let mut parent = NONE;
        loop {
            let x = cursor.node();
            let kind = kind_index(&x);
            let k = GRAMMAR.kinds[kind as usize].k;
            if k != K::Comment {
                let id = nodes.len() as u32;
                has_error |= k == K::Error || x.is_missing();
                nodes.push(Node {
                    s: start(x.start_byte()),
                    e: end(x.end_byte()),
                    parent,
                    end: id + 1,
                    kind,
                    k,
                    f: cursor
                        .field_id()
                        .map_or(F::None, |i| GRAMMAR.fields[usize::from(i.get())]),
                    named: x.is_named(),
                    exits: false,
                    has_break: false,
                    has_atoms: false,
                    in_assert: false,
                    in_sizeof: false,
                    condition_of: None,
                    stmt: id,
                    line_of_code: id,
                    enclosing_loop: NONE,
                    next_exit: NONE,
                });
                if !k.is_opaque() && cursor.goto_first_child() {
                    parent = id;
                    continue;
                }
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() || parent == NONE {
                    return Self { nodes, has_error };
                }
                let done = nodes.len() as u32;
                nodes[parent as usize].end = done;
                parent = nodes[parent as usize].parent;
                if parent == NONE {
                    return Self { nodes, has_error };
                }
            }
        }
    }

    pub fn len(&self) -> u32 {
        self.nodes.len() as u32
    }

    pub fn at(&self, n: NodeId) -> &Node {
        &self.nodes[n as usize]
    }

    pub fn k(&self, n: NodeId) -> K {
        self.at(n).k
    }

    pub fn kind_name(&self, n: NodeId) -> &'static str {
        GRAMMAR.kinds[self.at(n).kind as usize].name
    }

    fn info(&self, n: NodeId) -> &'static KindInfo {
        &GRAMMAR.kinds[self.at(n).kind as usize]
    }

    pub fn is_statement(&self, n: NodeId) -> bool {
        self.info(n).statement
    }

    pub fn is_declarator(&self, n: NodeId) -> bool {
        self.info(n).declarator
    }

    pub fn parent(&self, n: NodeId) -> Option<NodeId> {
        Some(self.at(n).parent).filter(|&p| p != NONE)
    }

    pub fn parent_kind(&self, n: NodeId) -> K {
        self.parent(n).map_or(K::Other, |p| self.k(p))
    }

    /// The node and everything below it, in preorder.
    pub fn subtree(&self, n: NodeId) -> std::ops::Range<NodeId> {
        n..self.at(n).end
    }

    pub fn contains(&self, ancestor: NodeId, n: NodeId) -> bool {
        self.subtree(ancestor).contains(&n)
    }

    pub fn has_kids(&self, n: NodeId) -> bool {
        self.at(n).end > n + 1
    }

    pub fn first_kid(&self, n: NodeId) -> Option<NodeId> {
        self.has_kids(n).then_some(n + 1)
    }

    pub fn kids(&self, n: NodeId) -> Siblings<'_> {
        Siblings {
            tree: self,
            next: n + 1,
            end: self.at(n).end,
        }
    }

    pub fn named_kids(&self, n: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.kids(n).filter(|&c| self.at(c).named)
    }

    /// The siblings that follow `n`.
    pub fn after(&self, n: NodeId) -> Siblings<'_> {
        let end = self.parent(n).map_or(0, |p| self.at(p).end);
        Siblings {
            tree: self,
            next: self.at(n).end,
            end,
        }
    }

    pub fn field(&self, n: NodeId, f: F) -> Option<NodeId> {
        self.kids(n).find(|&c| self.at(c).f == f)
    }

    /// The operator of an expression, as a node type.
    pub fn operator(&self, n: NodeId) -> K {
        self.field(n, F::Operator).map_or(K::Other, |o| self.k(o))
    }

    /// One step from a declarator towards the name it declares.
    pub fn inner_declarator(&self, n: NodeId, stop_at_identifier: bool) -> Option<NodeId> {
        self.field(n, F::Declarator).or_else(|| {
            self.kids(n).find(|&c| {
                self.is_declarator(c) || stop_at_identifier && self.k(c) == K::Identifier
            })
        })
    }

    /// What a cast or a pair of parentheses wraps.
    pub fn unwrapped(&self, n: NodeId) -> Option<NodeId> {
        self.field(n, F::Value)
            .or_else(|| self.named_kids(n).find(|&c| self.k(c) != K::TypeDescriptor))
    }

    /// The expression under any casts and parentheses.
    pub fn strip_casts(&self, mut n: NodeId) -> NodeId {
        while matches!(self.k(n), K::Cast | K::Paren) {
            match self.unwrapped(n) {
                Some(x) => n = x,
                None => break,
            }
        }
        n
    }

    /// The first ancestor that is not a cast or a pair of parentheses.
    pub fn use_site(&self, n: NodeId) -> Option<NodeId> {
        let mut p = self.parent(n)?;
        while matches!(self.k(p), K::Cast | K::Paren) {
            p = self.parent(p)?;
        }
        Some(p)
    }

    pub fn enclosing_loop(&self, n: NodeId) -> Option<NodeId> {
        Some(self.at(n).enclosing_loop).filter(|&l| l != NONE)
    }

    /// Can control plausibly flow forward from `a` to `b`, where `a` comes first in the text?
    pub fn reaches(&self, a: NodeId, b: NodeId) -> bool {
        let mut n = a;
        while let Some(p) = self.parent(n) {
            if self.contains(p, b) {
                break;
            }
            if self.k(n).is_exit() || self.k(p).is_block() && self.at(n).next_exit != NONE {
                return false;
            }
            n = p;
        }
        let Some(lca) = self.parent(n) else {
            return true;
        };
        let mut m = b;
        while self.parent(m) != Some(lca) {
            match self.parent(m) {
                Some(p) => m = p,
                None => return true,
            }
        }
        let kind = self.k(lca);
        if matches!(kind, K::If | K::Conditional)
            && self.at(n).f == F::Consequence
            && self.at(m).f == F::Alternative
        {
            return false;
        }
        if self.info(lca).preproc && matches!(self.k(m), K::PreprocElse | K::PreprocElif) {
            return false;
        }
        !(kind.is_block() && self.at(n).next_exit < m)
    }

    /// Fill in the derived facts. `callee` describes the function named by a call's function expression.
    pub fn derive(&mut self, source: &[u8], mut callee: impl FnMut(&Node) -> CalleeFacts) {
        let mut facts: Vec<(NodeId, CalleeFacts)> = Vec::new();
        for n in 0..self.len() {
            if self.k(n) == K::Call {
                if let Some(f) = self.field(n, F::Function) {
                    facts.push((n, callee(self.at(f))));
                }
            } else if self.k(n) == K::Identifier {
                let constant = text::is_caps(slice(source, self.at(n)));
                self.nodes[n as usize].has_atoms = !constant;
            }
        }
        let of = |n: NodeId| match facts.binary_search_by_key(&n, |x| x.0) {
            Ok(i) => facts[i].1,
            Err(_) => CalleeFacts::default(),
        };
        self.derive_down(&of);
        self.derive_up(&of);
    }

    /// Facts that come from ancestors: parents are visited first.
    fn derive_down(&mut self, callee: &dyn Fn(NodeId) -> CalleeFacts) {
        for n in 1..self.len() {
            let p = self.at(n).parent;
            let (k, f, named_statement) = (self.k(n), self.at(n).f, self.is_statement(n));
            let up = self.at(p);
            let pk = up.k;
            let stmt = if pk.is_block() { n } else { up.stmt };
            let line_of_code = if stmt == n || named_statement || k == K::Declaration {
                n
            } else {
                up.line_of_code
            };
            let condition_of = if p == ROOT {
                None
            } else if f == F::Condition || pk == K::For && f != F::Body {
                Some(pk)
            } else if named_statement {
                None
            } else {
                up.condition_of
            };
            let in_sizeof = !named_statement && (k == K::Sizeof || up.in_sizeof);
            let in_assert = up.in_assert || k == K::Call && callee(n).assertion;
            let enclosing_loop = if k.is_loop() { n } else { up.enclosing_loop };
            let node = &mut self.nodes[n as usize];
            node.stmt = stmt;
            node.line_of_code = line_of_code;
            node.condition_of = condition_of;
            node.in_sizeof = in_sizeof;
            node.in_assert = in_assert;
            node.enclosing_loop = enclosing_loop;
        }
    }

    /// Facts that come from children: later nodes are visited first.
    fn derive_up(&mut self, callee: &dyn Fn(NodeId) -> CalleeFacts) {
        for n in (0..self.len()).rev() {
            let k = self.k(n);
            let exits = self.always_leaves(n, callee);
            let has_atoms = self.depends_on_variables(n, callee);
            let has_break = k == K::Break || self.kids(n).any(|c| self.at(c).has_break);
            let named = self.at(n).named;
            let next = self.after(n).next();
            let next_exit = if named && exits {
                n
            } else {
                next.map_or(NONE, |s| self.at(s).next_exit)
            };
            let node = &mut self.nodes[n as usize];
            node.exits = exits;
            node.has_atoms = has_atoms;
            node.has_break = has_break;
            node.next_exit = next_exit;
        }
    }

    fn always_leaves(&self, n: NodeId, callee: &dyn Fn(NodeId) -> CalleeFacts) -> bool {
        let exits = |c: Option<NodeId>| c.is_some_and(|c| self.at(c).exits);
        match self.k(n) {
            k if k.is_exit() => true,
            K::Compound | K::ElseClause | K::Labeled | K::Case => {
                self.named_kids(n).any(|c| self.at(c).exits)
            }
            K::Switch => {
                // Leaves only if some case is the default, the last case leaves and no case breaks out.
                let Some(body) = self.field(n, F::Body) else {
                    return false;
                };
                let mut last = None;
                let (mut has_default, mut breaks) = (false, false);
                for c in self.kids(body).filter(|&c| self.k(c) == K::Case) {
                    has_default |= self.first_kid(c).is_some_and(|x| self.k(x) == K::Default);
                    breaks |= self.at(c).has_break;
                    last = Some(c);
                }
                has_default && !breaks && exits(last)
            }
            K::If => exits(self.field(n, F::Alternative)) && exits(self.field(n, F::Consequence)),
            K::ExpressionStatement => {
                let call = self.first_kid(n).filter(|&c| self.k(c) == K::Call);
                call.is_some_and(|c| callee(c).noreturn)
            }
            _ => false,
        }
    }

    /// Whether an integer expression depends on any variable (see `Func::atoms`); children are already known.
    fn depends_on_variables(&self, n: NodeId, callee: &dyn Fn(NodeId) -> CalleeFacts) -> bool {
        let has = |c: Option<NodeId>| c.is_some_and(|c| self.at(c).has_atoms);
        match self.expression(n) {
            Expression::Constant => false,
            // Told apart from constants by name, before this pass.
            Expression::Name => self.at(n).has_atoms,
            Expression::Path => true,
            Expression::Assigned => has(self.field(n, F::Right)),
            Expression::Call => callee(n).transparent && has(self.field(n, F::Arguments)),
            Expression::Masked => has(self.field(n, F::Right)),
            Expression::Parts => self.named_kids(n).any(|c| self.at(c).has_atoms),
        }
    }

    /// How an integer expression depends on its parts.
    pub fn expression(&self, n: NodeId) -> Expression {
        match self.k(n) {
            K::Sizeof
            | K::TypeDescriptor
            | K::StringLiteral
            | K::NumberLiteral
            | K::CharLiteral
            | K::Offsetof
            | K::Alignof => Expression::Constant,
            K::Identifier => Expression::Name,
            // An address, not a value.
            K::Pointer if self.first_kid(n).is_some_and(|c| self.k(c) == K::Amp) => {
                Expression::Constant
            }
            K::Field | K::Subscript => Expression::Path,
            K::Assignment => Expression::Assigned,
            K::Call => Expression::Call,
            K::Binary => match self.operator(n) {
                K::Amp | K::Percent | K::Shr => Expression::Masked,
                K::Lt | K::Gt | K::Le | K::Ge | K::EqEq | K::Ne | K::AndAnd | K::OrOr => {
                    Expression::Constant
                }
                _ => Expression::Parts,
            },
            // Usually an explicit clamp.
            K::Conditional => Expression::Constant,
            _ => Expression::Parts,
        }
    }

    /// The S-expression of the tree: `(type[:line][ "op"|leaf][ children...])`. Named nodes only. The line is the start
    /// line, left out when it is the parent's; operators and leaf text that are not plain words are JSON strings.
    pub fn s_expression(&self, source: &[u8], line_of: impl Fn(u32) -> u32) -> String {
        enum Step {
            Open(NodeId, u32),
            Close,
        }
        let mut out = String::new();
        let mut steps = vec![Step::Open(ROOT, 0)];
        while let Some(step) = steps.pop() {
            let Step::Open(n, parent_line) = step else {
                out.push(')');
                continue;
            };
            let node = self.at(n);
            let line = line_of(node.s);
            out.push_str(if out.is_empty() { "(" } else { " (" });
            out.push_str(self.kind_name(n));
            if line != parent_line {
                out.push(':');
                out.push_str(&line.to_string());
            }
            if matches!(
                node.k,
                K::Binary | K::Unary | K::Assignment | K::Update | K::Pointer | K::Field
            ) {
                let is_paren = |c| matches!(self.k(c), K::OpenParen | K::CloseParen | K::Empty);
                if let Some(op) = self.kids(n).find(|&c| !self.at(c).named && !is_paren(c)) {
                    out.push_str(" \"");
                    out.push_str(self.kind_name(op));
                    out.push('"');
                }
            }
            let first = steps.len();
            steps.push(Step::Close);
            steps.extend(self.named_kids(n).map(|c| Step::Open(c, line)));
            if steps.len() == first + 1 {
                push_leaf(&mut out, node.k, slice(source, node));
            }
            steps[first + 1..].reverse();
        }
        out
    }
}

fn push_leaf(out: &mut String, k: K, source: &[u8]) {
    const SILENT: [K; 8] = [
        K::Compound,
        K::ArgumentList,
        K::ParameterList,
        K::Break,
        K::Continue,
        K::Return,
        K::InitializerList,
        K::ExpressionStatement,
    ];
    if SILENT.contains(&k) {
        return;
    }
    let text = text::decode(source);
    out.push(' ');
    if !text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || c == '_') {
        out.push_str(&text);
    } else {
        out.push_str(&serde_json::Value::String(text).to_string());
    }
}

/// The source of a node. A shifted node can end before it starts: that is empty text.
pub fn slice<'a>(source: &'a [u8], node: &Node) -> &'a [u8] {
    source.get(node.s as usize..node.e as usize).unwrap_or(&[])
}

pub enum Expression {
    /// Depends on nothing a caller controls.
    Constant,
    Name,
    /// A field or an array element.
    Path,
    Assigned,
    Call,
    /// `x & y`, `x % y`, `x >> y`: bounded when `y` is a constant.
    Masked,
    Parts,
}

pub struct Siblings<'a> {
    tree: &'a Tree,
    next: u32,
    end: u32,
}

impl Iterator for Siblings<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        if self.next >= self.end {
            return None;
        }
        let n = self.next;
        self.next = self.tree.at(n).end;
        Some(n)
    }
}
