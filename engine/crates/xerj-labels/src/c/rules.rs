//! The rules file, compiled.
//!
//! Every function name, macro, lock convention, taint source and feature name comes from here; the engine itself knows
//! only C. Only `functions` and `sink_classes` are required. A missing section turns off the checks that need it.

use super::pattern::Pat;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path};

/// One structural check of the engine. The rules file decides which run and what each is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Check {
    CopyLenUnbounded,
    AllocMulUnbounded,
    AllocSizeTainted,
    CopyLenTainted,
    IndexTainted,
    SignedLen,
    AssertOnlyBound,
    HeapUnzeroedExport,
    StackUnzeroedExport,
    DropRelock,
    FreeThenUse,
    ReleaseThenUse,
    RefUnlocked,
    DoubleFetch,
    UnlockMissing,
    LoopTaintedBound,
    BufStalePtr,
    BufResultUnchecked,
    AllocNullUnchecked,
    ResultIgnored,
    SleepUnderMutex,
    UnboundedStrToFixed,
    CheckPresent,
    CheckAbsent,
}

impl Check {
    const ALL: [(&'static str, Self); 24] = [
        ("copy_len_unbounded", Self::CopyLenUnbounded),
        ("alloc_mul_unbounded", Self::AllocMulUnbounded),
        ("alloc_size_tainted", Self::AllocSizeTainted),
        ("copy_len_tainted", Self::CopyLenTainted),
        ("index_tainted", Self::IndexTainted),
        ("signed_len", Self::SignedLen),
        ("assert_only_bound", Self::AssertOnlyBound),
        ("heap_unzeroed_export", Self::HeapUnzeroedExport),
        ("stack_unzeroed_export", Self::StackUnzeroedExport),
        ("drop_relock", Self::DropRelock),
        ("free_then_use", Self::FreeThenUse),
        ("release_then_use", Self::ReleaseThenUse),
        ("ref_unlocked", Self::RefUnlocked),
        ("double_fetch", Self::DoubleFetch),
        ("unlock_missing", Self::UnlockMissing),
        ("loop_tainted_bound", Self::LoopTaintedBound),
        ("buf_stale_ptr", Self::BufStalePtr),
        ("buf_result_unchecked", Self::BufResultUnchecked),
        ("alloc_null_unchecked", Self::AllocNullUnchecked),
        ("result_ignored", Self::ResultIgnored),
        ("sleep_under_mutex", Self::SleepUnderMutex),
        ("unbounded_str_to_fixed", Self::UnboundedStrToFixed),
        ("check_present", Self::CheckPresent),
        ("check_absent", Self::CheckAbsent),
    ];

    fn parse(id: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == id).map(|&(_, c)| c)
    }
}

/// What a catalogued function does, as a bit set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Roles(u32);

impl Roles {
    pub const COPYIN_LEN: Self = Self(1);
    pub const COPY_LEN: Self = Self(1 << 1);
    pub const ALLOC: Self = Self(1 << 2);
    pub const ALLOC_SIZE: Self = Self(1 << 3);
    pub const ALLOC_ITEM: Self = Self(1 << 4);
    pub const ALLOC_ARRAY: Self = Self(1 << 5);
    pub const COPYOUT_SRC: Self = Self(1 << 6);
    pub const FREE: Self = Self(1 << 7);
    pub const RELEASE: Self = Self(1 << 8);
    pub const USER_FETCH: Self = Self(1 << 9);
    pub const TAINTS_DST: Self = Self(1 << 10);
    pub const TAINTS_DST_PACKET: Self = Self(1 << 11);
    pub const MUST_CHECK: Self = Self(1 << 12);
    pub const SLEEPS: Self = Self(1 << 13);
    pub const ASSERT: Self = Self(1 << 14);
    pub const BUF_MOVE: Self = Self(1 << 15);
    pub const BUF_INPLACE: Self = Self(1 << 16);
    pub const BUF_NULLABLE: Self = Self(1 << 17);
    pub const BUF_PTR: Self = Self(1 << 18);
    pub const WIRE_PTR: Self = Self(1 << 19);
    pub const UNBOUNDED_STR: Self = Self(1 << 20);
    pub const UNBOUNDED_FMT: Self = Self(1 << 21);
    pub const REF_ACQUIRE: Self = Self(1 << 22);
    pub const NORETURN: Self = Self(1 << 23);

    /// Any function that returns new memory.
    pub const ANY_ALLOC: Self =
        Self(Self::ALLOC.0 | Self::ALLOC_SIZE.0 | Self::ALLOC_ITEM.0 | Self::ALLOC_ARRAY.0);

    /// Any function that returns a pointer into received data.
    pub const ANY_WIRE_PTR: Self = Self(Self::BUF_PTR.0 | Self::WIRE_PTR.0);

    const NAMES: [(&'static str, Self); 24] = [
        ("copyin_len", Self::COPYIN_LEN),
        ("copy_len", Self::COPY_LEN),
        ("alloc", Self::ALLOC),
        ("alloc_size", Self::ALLOC_SIZE),
        ("alloc_item", Self::ALLOC_ITEM),
        ("alloc_array", Self::ALLOC_ARRAY),
        ("copyout_src", Self::COPYOUT_SRC),
        ("free", Self::FREE),
        ("release", Self::RELEASE),
        ("user_fetch", Self::USER_FETCH),
        ("taints_dst", Self::TAINTS_DST),
        ("taints_dst_packet", Self::TAINTS_DST_PACKET),
        ("result_must_check", Self::MUST_CHECK),
        ("sleeps", Self::SLEEPS),
        ("assert", Self::ASSERT),
        ("buf_move", Self::BUF_MOVE),
        ("buf_inplace", Self::BUF_INPLACE),
        ("buf_result_nullable", Self::BUF_NULLABLE),
        ("buf_ptr", Self::BUF_PTR),
        ("wire_ptr", Self::WIRE_PTR),
        ("unbounded_str", Self::UNBOUNDED_STR),
        ("unbounded_fmt", Self::UNBOUNDED_FMT),
        ("ref_acquire", Self::REF_ACQUIRE),
        ("noreturn", Self::NORETURN),
    ];

    fn parse(names: &[String]) -> Result<Self> {
        let mut bits = 0;
        for n in names {
            match Self::NAMES.iter().find(|(k, _)| k == n) {
                Some((_, r)) => bits |= r.0,
                None => bail!("unknown role {n:?}"),
            }
        }
        Ok(Self(bits))
    }

    /// Has any of the given roles.
    pub fn any(self, of: Self) -> bool {
        self.0 & of.0 != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// A catalogued function. `*_arg` fields are argument positions, counted from 0.
#[derive(Debug, Clone)]
pub struct FnRule {
    pub sink_class: String,
    pub why: String,
    pub roles: Roles,
    pub cwe: Vec<String>,
    pub safe_alternative: Option<String>,
    /// A call that makes this one safe under a mutex.
    pub sleep_guard: Option<String>,
    /// Its presence counts as an access check.
    pub is_check: bool,
    pub len_arg: Option<usize>,
    pub size_arg: Option<usize>,
    pub obj_arg: Option<usize>,
    pub src_arg: Option<usize>,
    pub user_arg: Option<usize>,
    pub kernel_arg: Option<usize>,
    pub flags_arg: Option<usize>,
}

impl FnRule {
    /// The argument `arg` when the function has `role`.
    pub fn arg_for(&self, role: Roles, arg: Option<usize>) -> Option<usize> {
        arg.filter(|_| self.roles.any(role))
    }

    pub fn copyin_len(&self) -> Option<usize> {
        self.arg_for(Roles::COPYIN_LEN, self.len_arg)
    }

    pub fn copy_len(&self) -> Option<usize> {
        self.arg_for(Roles::COPY_LEN, self.len_arg)
    }

    pub fn alloc_size(&self) -> Option<usize> {
        self.arg_for(Roles::ALLOC_SIZE, self.size_arg)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SinkClass {
    pub why: String,
    pub cwe: Vec<String>,
}

#[derive(Debug, Default)]
pub struct AllocFlags {
    pub zero: Pat,
    pub may_sleep: Pat,
    pub may_fail: Pat,
    pub literal: Pat,
}

#[derive(Debug, Default)]
pub struct Locks {
    pub lock: Pat,
    pub unlock_marker: Pat,
    pub not_lock: Pat,
    pub mutex: Pat,
    pub context: Pat,
    pub handoff: Pat,
    pub consumers: Pat,
    /// Function name to (is it the lock side, group both sides share).
    pub pairs: HashMap<String, (bool, String)>,
    /// Lower-case lock name to the name it is compared under.
    pub aliases: HashMap<String, String>,
}

#[derive(Debug)]
pub struct TaintParam {
    pub name: Pat,
    pub ty: Pat,
    /// Applies only when some parameter of the function matches.
    pub if_param: Option<Pat>,
}

#[derive(Debug, Default)]
pub struct Taint {
    pub params: Vec<TaintParam>,
    pub paths: HashSet<String>,
    /// Function name to the path it bounds.
    pub clamps: HashMap<String, String>,
    pub fetch: bool,
    pub packet: bool,
}

/// How much text the parser would choke on is rewritten before parsing.
#[derive(Debug, Default)]
pub struct Masks {
    pub attributes: Pat,
    pub attribute_functions: Pat,
    /// Matched against a whole macro name.
    pub loop_macros: Pat,
    /// Macros that define a function: name pattern and the argument holding the real name.
    pub function_macros: Vec<(Pat, usize)>,
}

#[derive(Debug)]
pub struct FieldEntry {
    pub field: Pat,
    pub kind: String,
    pub file: Pat,
}

#[derive(Debug)]
pub struct MacroEntry {
    pub name: Pat,
    pub arg: usize,
    pub kind: String,
    pub name_match: Pat,
}

#[derive(Debug, Deserialize)]
pub struct SyscallTable {
    pub path: String,
    #[serde(default)]
    pub prefixes: Vec<String>,
}

/// Where control enters the program from outside, and how far it is followed.
#[derive(Debug)]
pub struct EntryPoints {
    pub reach_depth: u32,
    pub max_definitions: usize,
    pub check_depth: u32,
    pub check_kinds: HashSet<String>,
    pub fields: Vec<FieldEntry>,
    pub macros: Vec<MacroEntry>,
    /// Callee to (argument that is registered, kind).
    pub calls: HashMap<String, Vec<(usize, String)>>,
    pub params: Vec<(Pat, String)>,
    pub syscall_names: Vec<Pat>,
    pub syscall_param: Pat,
    pub syscall_tables: Vec<SyscallTable>,
    pub compat_prefixes: BTreeMap<String, String>,
    pub abi_prefixes: Vec<String>,
}

/// Compiled rules. Cheap to share between threads.
#[derive(Debug)]
pub struct CRules {
    functions: Vec<FnRule>,
    by_name: HashMap<Box<[u8]>, usize>,
    pub(super) classes: HashMap<String, SinkClass>,
    /// Name pattern, class and reason, for functions the catalogue does not list.
    pub(super) patterns: Vec<(Pat, String, String)>,
    features: HashMap<Check, String>,
    pub(super) flags: AllocFlags,
    pub(super) locks: Locks,
    pub(super) taint: Taint,
    pub(super) masks: Masks,
    /// Registration macros at the start of a line.
    pub(super) top_macros: Option<regex::bytes::Regex>,
    pub(super) bounding: Pat,
    pub(super) transparent: Pat,
    pub(super) non_use: Pat,
    pub(super) no_padding: Pat,
    pub(super) fresh: Pat,
    pub(super) error_return: Pat,
    pub(super) alloc_like: Pat,
    pub(super) noreturn: HashSet<String>,
    /// Function name and parameter patterns of handlers that should check the caller.
    pub(super) entry_like: Vec<(Pat, Pat)>,
    pub(super) entry: EntryPoints,
    pub(super) subsystem_depth: BTreeMap<String, usize>,
}

impl CRules {
    /// Compile merged rules. Unknown roles or checks, bad patterns and wrong types are errors.
    pub fn from_value(value: &serde_json::Value) -> Result<Self> {
        let raw = Raw::deserialize(value).context("C rules")?;
        raw.compile()
    }

    pub(super) fn function(&self, name: &[u8]) -> Option<&FnRule> {
        self.by_name.get(name).map(|&i| &self.functions[i])
    }

    /// The name the rules give to a check, or `None` when it is off.
    pub fn feature(&self, check: Check) -> Option<&str> {
        self.features.get(&check).map(String::as_str)
    }

    /// Class, reason and CWE ids of a call to `callee`, or `None` when it is not a sink.
    pub fn sink(&self, callee: &str) -> Option<(&str, &str)> {
        if let Some(f) = self.function(callee.as_bytes()) {
            return Some((&f.sink_class, &f.why));
        }
        let name = super::text::seen(callee.as_bytes());
        self.patterns
            .iter()
            .find(|(p, _, _)| p.is_match(&name))
            .map(|(_, class, why)| (class.as_str(), why.as_str()))
    }
}

// ---- the file as written

#[derive(Deserialize)]
struct Raw {
    functions: Vec<RawFn>,
    sink_classes: HashMap<String, RawClass>,
    #[serde(default)]
    function_patterns: Vec<RawFnPattern>,
    #[serde(default)]
    features: BTreeMap<String, RawFeature>,
    #[serde(default)]
    engine: RawEngine,
    #[serde(default)]
    parser: RawParser,
    #[serde(default)]
    entry_points: RawEntry,
    #[serde(default)]
    source: RawSource,
}

#[derive(Deserialize)]
struct RawFn {
    name: String,
    sink_class: String,
    why: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    cwe: Vec<String>,
    safe_alternative: Option<String>,
    sleep_guard: Option<String>,
    len_arg: Option<usize>,
    size_arg: Option<usize>,
    obj_arg: Option<usize>,
    src_arg: Option<usize>,
    user_arg: Option<usize>,
    kernel_arg: Option<usize>,
    flags_arg: Option<usize>,
}

#[derive(Deserialize)]
struct RawClass {
    #[serde(default)]
    why: String,
    #[serde(default)]
    cwe: Vec<String>,
}

#[derive(Deserialize)]
struct RawFnPattern {
    pattern: String,
    sink_class: String,
    why: Option<String>,
}

#[derive(Deserialize)]
struct RawFeature {
    check: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawEngine {
    alloc_flags: RawFlags,
    bounding_calls: Option<String>,
    transparent_calls: Option<String>,
    extra_noreturn: Vec<String>,
    non_use_calls: Option<String>,
    check_classes: Vec<String>,
    padding_free_types: Option<String>,
    locks: RawLocks,
    fresh_object: Option<String>,
    error_return: Option<String>,
    alloc_like: Option<String>,
    taint: RawTaint,
    entry_like: Vec<RawEntryLike>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawFlags {
    zero: Option<String>,
    may_sleep: Option<String>,
    may_fail: Option<String>,
    literal: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawLocks {
    lock: Option<String>,
    unlock_marker: Option<String>,
    not_lock: Option<String>,
    pairs: Vec<RawPair>,
    aliases: HashMap<String, String>,
    mutex: Option<String>,
    consumers: Option<String>,
    context: Option<String>,
    handoff: Option<String>,
}

#[derive(Deserialize)]
struct RawPair {
    lock: String,
    unlock: String,
    group: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawTaint {
    params: Vec<RawTaintParam>,
    paths: Vec<String>,
    clamping_calls: HashMap<String, String>,
    fetch_label: Option<String>,
    packet_label: Option<String>,
}

#[derive(Deserialize)]
struct RawTaintParam {
    name: String,
    #[serde(rename = "type", default)]
    ty: String,
    if_param: Option<String>,
}

#[derive(Deserialize)]
struct RawEntryLike {
    #[serde(default)]
    name: String,
    param: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawParser {
    attributes: Option<String>,
    attribute_functions: Option<String>,
    loop_macros: Option<String>,
    function_macros: Vec<RawFnMacro>,
}

#[derive(Deserialize)]
struct RawFnMacro {
    pattern: String,
    name_arg: usize,
}

#[derive(Deserialize)]
#[serde(default)]
struct RawEntry {
    reach_depth: u32,
    max_definitions: usize,
    check_depth: u32,
    check_kinds: HashSet<String>,
    fields: Vec<RawField>,
    macros: Vec<RawMacro>,
    calls: Vec<RawCall>,
    params: Vec<RawParam>,
    syscall_name_patterns: Vec<String>,
    syscall_param: Option<String>,
    syscall_tables: Vec<SyscallTable>,
    compat_prefixes: BTreeMap<String, String>,
    syscall_abi_prefixes: Vec<String>,
}

impl Default for RawEntry {
    fn default() -> Self {
        Self {
            reach_depth: 4,
            max_definitions: 6,
            check_depth: 2,
            check_kinds: HashSet::new(),
            fields: Vec::new(),
            macros: Vec::new(),
            calls: Vec::new(),
            params: Vec::new(),
            syscall_name_patterns: Vec::new(),
            syscall_param: None,
            syscall_tables: Vec::new(),
            compat_prefixes: BTreeMap::new(),
            syscall_abi_prefixes: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct RawField {
    field: String,
    kind: String,
    #[serde(default)]
    file: String,
}

#[derive(Deserialize)]
struct RawMacro {
    #[serde(rename = "macro")]
    name: String,
    arg: usize,
    kind: String,
    #[serde(default)]
    name_match: String,
}

#[derive(Deserialize)]
struct RawCall {
    callee: String,
    arg: usize,
    kind: String,
}

#[derive(Deserialize)]
struct RawParam {
    param: String,
    kind: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawSource {
    subsystem_depth: BTreeMap<String, usize>,
}

fn search(src: &Option<String>) -> Result<Pat> {
    src.as_deref().map_or(Ok(Pat::Never), Pat::search)
}

fn prefix(src: &Option<String>) -> Result<Pat> {
    src.as_deref().map_or(Ok(Pat::Never), Pat::prefix)
}

/// A flag name counts from a word boundary on.
fn flag(src: &Option<String>) -> Result<Pat> {
    match src {
        Some(s) => Pat::search(&format!(r"\b(?:{s})")),
        None => Ok(Pat::Never),
    }
}

/// An argument list with up to three nested levels of parentheses.
const ARGUMENTS: &str = r"\s*\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)";

impl Raw {
    fn compile(self) -> Result<CRules> {
        let classes: HashMap<_, _> = self
            .sink_classes
            .into_iter()
            .map(|(k, c)| {
                (
                    k,
                    SinkClass {
                        why: c.why,
                        cwe: c.cwe,
                    },
                )
            })
            .collect();
        let class_why = |class: &str, who: &str| match classes.get(class) {
            Some(c) => Ok(c.why.clone()),
            None => bail!("{who}: unknown sink class {class:?}"),
        };
        let e = self.engine;

        let mut functions = Vec::with_capacity(self.functions.len());
        let mut by_name = HashMap::new();
        for f in self.functions {
            let class_why = class_why(&f.sink_class, &f.name)?;
            let roles = Roles::parse(&f.roles).with_context(|| format!("function {}", f.name))?;
            by_name.insert(f.name.as_bytes().into(), functions.len());
            functions.push(FnRule {
                why: f.why.filter(|w| !w.is_empty()).unwrap_or(class_why),
                is_check: e.check_classes.contains(&f.sink_class),
                roles,
                sink_class: f.sink_class,
                cwe: f.cwe,
                safe_alternative: f.safe_alternative.filter(|s| !s.is_empty()),
                sleep_guard: f.sleep_guard.filter(|s| !s.is_empty()),
                len_arg: f.len_arg,
                size_arg: f.size_arg,
                obj_arg: f.obj_arg,
                src_arg: f.src_arg,
                user_arg: f.user_arg,
                kernel_arg: f.kernel_arg,
                flags_arg: f.flags_arg,
            });
        }

        let mut patterns = Vec::new();
        for p in self.function_patterns {
            let why = class_why(&p.sink_class, &p.pattern)?;
            patterns.push((Pat::search(&p.pattern)?, p.sink_class, p.why.unwrap_or(why)));
        }

        let mut features = HashMap::new();
        for (name, f) in self.features {
            let check = Check::parse(&f.check)
                .with_context(|| format!("feature {name}: unknown check {:?}", f.check))?;
            features.insert(check, name);
        }

        let mut entry_like = Vec::new();
        for x in &e.entry_like {
            entry_like.push((Pat::search(&x.name)?, Pat::search(&x.param)?));
        }

        Ok(CRules {
            functions,
            by_name,
            patterns,
            features,
            flags: AllocFlags {
                zero: flag(&e.alloc_flags.zero)?,
                may_sleep: flag(&e.alloc_flags.may_sleep)?,
                may_fail: flag(&e.alloc_flags.may_fail)?,
                literal: flag(&e.alloc_flags.literal)?,
            },
            locks: e.locks.compile()?,
            taint: e.taint.compile()?,
            masks: self.parser.compile()?,
            top_macros: top_macros(&self.entry_points.macros)?,
            bounding: prefix(&e.bounding_calls)?,
            transparent: prefix(&e.transparent_calls)?,
            non_use: search(&e.non_use_calls)?,
            no_padding: search(&e.padding_free_types)?,
            fresh: search(&e.fresh_object)?,
            error_return: prefix(&e.error_return)?,
            alloc_like: search(&e.alloc_like)?,
            noreturn: e.extra_noreturn.into_iter().collect(),
            entry_like,
            entry: self.entry_points.compile()?,
            subsystem_depth: self.source.subsystem_depth,
            classes,
        })
    }
}

/// Registration macros are given as `^NAME$`; here they are looked for at the start of any line.
fn top_macros(macros: &[RawMacro]) -> Result<Option<regex::bytes::Regex>> {
    if macros.is_empty() {
        return Ok(None);
    }
    let names: Vec<_> = macros
        .iter()
        .map(|m| m.name.trim_matches(['^', '$']))
        .collect();
    let src = format!(r"(?m)^[ \t]*({})[ \t]*\(", names.join("|"));
    let re = regex::bytes::RegexBuilder::new(&src).unicode(false).build();
    re.map(Some).context("entry point macros")
}

impl RawLocks {
    fn compile(self) -> Result<Locks> {
        let mut pairs = HashMap::new();
        for p in self.pairs {
            pairs.insert(p.lock, (true, p.group.clone()));
            pairs.insert(p.unlock, (false, p.group));
        }
        Ok(Locks {
            lock: search(&self.lock)?,
            unlock_marker: search(&self.unlock_marker)?,
            not_lock: search(&self.not_lock)?,
            mutex: prefix(&self.mutex)?,
            context: search(&self.context)?,
            handoff: search(&self.handoff)?,
            consumers: search(&self.consumers.filter(|s| !s.is_empty()))?,
            pairs,
            aliases: self.aliases,
        })
    }
}

impl RawTaint {
    fn compile(self) -> Result<Taint> {
        let mut params = Vec::new();
        for p in &self.params {
            params.push(TaintParam {
                name: Pat::search(&p.name)?,
                ty: Pat::search(&p.ty)?,
                if_param: p.if_param.as_deref().map(Pat::search).transpose()?,
            });
        }
        Ok(Taint {
            params,
            paths: self.paths.into_iter().collect(),
            clamps: self.clamping_calls,
            fetch: self.fetch_label.is_some(),
            packet: self.packet_label.is_some(),
        })
    }
}

impl RawParser {
    fn compile(self) -> Result<Masks> {
        let given = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
        let mut function_macros = Vec::new();
        for m in &self.function_macros {
            function_macros.push((Pat::prefix(&m.pattern)?, m.name_arg));
        }
        Ok(Masks {
            attributes: search(&given(&self.attributes))?,
            attribute_functions: search(&given(&self.attribute_functions).map(|s| s + ARGUMENTS))?,
            loop_macros: given(&self.loop_macros).map_or(Ok(Pat::Never), |s| Pat::whole(&s))?,
            function_macros,
        })
    }
}

impl RawEntry {
    fn compile(self) -> Result<EntryPoints> {
        let mut fields = Vec::new();
        for f in self.fields {
            fields.push(FieldEntry {
                field: Pat::prefix(&f.field)?,
                kind: f.kind,
                file: Pat::search(&f.file)?,
            });
        }
        let mut macros = Vec::new();
        for m in self.macros {
            macros.push(MacroEntry {
                name: Pat::prefix(&m.name)?,
                arg: m.arg,
                kind: m.kind,
                name_match: Pat::search(&m.name_match)?,
            });
        }
        let mut calls: HashMap<String, Vec<_>> = HashMap::new();
        for c in self.calls {
            calls.entry(c.callee).or_default().push((c.arg, c.kind));
        }
        let mut params = Vec::new();
        for p in self.params {
            params.push((Pat::search(&p.param)?, p.kind));
        }
        for t in &self.syscall_tables {
            // Rules can come from a downloaded pack: they may only name files inside the tree.
            if !Path::new(&t.path)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                bail!("syscall table outside the source tree: {:?}", t.path);
            }
        }
        let names = &self.syscall_name_patterns;
        Ok(EntryPoints {
            reach_depth: self.reach_depth,
            max_definitions: self.max_definitions,
            check_depth: self.check_depth,
            check_kinds: self.check_kinds,
            fields,
            macros,
            calls,
            params,
            syscall_names: names
                .iter()
                .map(|p| Pat::prefix(p))
                .collect::<Result<_>>()?,
            syscall_param: search(&self.syscall_param)?,
            syscall_tables: self.syscall_tables,
            compat_prefixes: self.compat_prefixes,
            abi_prefixes: self.syscall_abi_prefixes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn functions_and_classes_are_enough() {
        let r = CRules::from_value(&json!({
            "functions": [{"name": "strcpy", "sink_class": "copy"}],
            "sink_classes": {"copy": {"why": "No bound."}}
        }))
        .unwrap();
        assert_eq!(r.sink("strcpy"), Some(("copy", "No bound.")));
        assert_eq!(r.sink("memcpy"), None);
        assert_eq!(r.feature(Check::FreeThenUse), None);
    }

    #[test]
    fn bad_rules_are_errors() {
        let class = json!({"c": {"why": "w"}});
        for bad in [
            json!(null),
            json!({"functions": []}),
            json!({"functions": [{"name": "f", "sink_class": "nope"}], "sink_classes": class}),
            json!({"functions": [{"name": "f", "sink_class": "c", "roles": ["x"]}], "sink_classes": class}),
            json!({"functions": [{"name": "f", "sink_class": "c", "len_arg": -1}], "sink_classes": class}),
            json!({"functions": [], "sink_classes": class, "features": {"f": {"check": "x"}}}),
            json!({"functions": [], "sink_classes": class, "engine": {"bounding_calls": "("}}),
            json!({"functions": [], "sink_classes": class,
                   "entry_points": {"syscall_tables": [{"path": "../x"}]}}),
        ] {
            assert!(CRules::from_value(&bad).is_err(), "{bad}");
        }
    }
}
