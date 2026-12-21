"""castlib: tolerant C function extraction and structural SAST facts, driven by a rules file.

Public API (CONTRACT.md):
    functions(text, path="", rules=None) -> list[dict]
      name, line, end_line, signature, params, code, calls, sinks, sink_classes, features, shape, call_sites
      extra keys: feature_at ["feature:line"], parse ("ok"|"error"|"recovered"), fnptrs [[field, function]], static
    ast(text, path="", rules=None) -> str     compact S-expression, one line per function found in text
    parse_file(text, path, rules=None, want_ast=False) -> (functions, stats, initialisers)
    load_rules(path) -> Rules; DEFAULT_RULES is ../rules/freebsd.json (or $SAST_RULES)

The engine is stack-agnostic: every function name, macro, lock convention, taint source and feature
description comes from the rules file. All facts are syntactic, intra-function heuristics: places to
LOOK, never confirmed vulnerabilities. No types, no preprocessing, no aliasing, no path feasibility.

How it stays tolerant: macros tree-sitter cannot parse (FOREACH loops, attributes, types passed as
macro arguments) are overwritten by same-length text, so byte offsets still index the ORIGINAL source,
and all reported code comes from the original. Functions that still fail are re-parsed with
#else/#elif branches blanked, then one at a time.

S-expression: (type[:line][ "op"|leaf][ children...]). Named nodes only; ":line" is the start line and is
omitted when equal to the parent's start line; operators and leaf text that are not plain words are
JSON strings; a field-access operator, unary/binary/assignment operator precedes the children.
"""
import json
import os
import re
import sys
import zlib
from bisect import bisect_right
import tree_sitter
import tree_sitter_c

LANG = tree_sitter.Language(tree_sitter_c.language())
_PARSER = tree_sitter.Parser(LANG)
DEFAULT_RULES = os.environ.get('SAST_RULES') or os.path.join(os.path.dirname(os.path.abspath(__file__)), 'rules', 'freebsd.json')
SHAPE_K = 7        # tokens per shingle
SHAPE_MAX = 256    # bottom-k sketch size: the smallest hashes are kept, so sketches are comparable
_NEVER = re.compile(r'(?!)')


class Rules:
    """compiled form of a rules file"""

    def __init__(self, raw):
        self.raw = raw
        cls = raw['sink_classes']
        self.sinks = {}
        self.fn = {}
        for f in raw['functions']:
            self.sinks[f['name']] = (f['sink_class'], f.get('why') or cls[f['sink_class']]['why'])
            self.fn[f['name']] = f
        self.patterns = [(re.compile(p['pattern']), (p['sink_class'], p['why'])) for p in raw.get('function_patterns', [])]
        self._pat = {}
        self.feature = {v['check']: k for k, v in raw['features'].items()}

        def arg(role, key):
            return {n: f[key] for n, f in self.fn.items() if role in f.get('roles', ()) and key in f}

        def role(r):
            return {n for n, f in self.fn.items() if r in f.get('roles', ())}
        self.copyin_len = arg('copyin_len', 'len_arg')
        self.copy_len = arg('copy_len', 'len_arg')
        self.alloc_size = arg('alloc_size', 'size_arg')
        self.alloc_any = role('alloc') | role('alloc_size') | role('alloc_item') | role('alloc_array')
        self.alloc_plain = role('alloc')
        self.alloc_item = arg('alloc_item', 'obj_arg')
        self.alloc_array = role('alloc_array')
        self.copyout_src = arg('copyout_src', 'src_arg')
        self.free = arg('free', 'obj_arg')
        self.release = arg('release', 'obj_arg')
        self.user_fetch = arg('user_fetch', 'user_arg')
        self.taints = {n: (f['kernel_arg'], 'fetch_label' if 'taints_dst' in f['roles'] else 'packet_label')
                       for n, f in self.fn.items() if 'kernel_arg' in f and {'taints_dst', 'taints_dst_packet'} & set(f.get('roles', ()))}
        self.must_check = role('result_must_check')
        self.sleeps = role('sleeps')
        self.asserts = role('assert')
        self.buf_move = role('buf_move')
        self.buf_inplace = role('buf_inplace')
        self.buf_nullable = role('buf_result_nullable')
        self.buf_ptr = role('buf_ptr')
        self.unbounded_str = role('unbounded_str')
        self.unbounded_fmt = role('unbounded_fmt')
        self.ref_acquire = role('ref_acquire')
        self.wire_ptr = role('buf_ptr') | role('wire_ptr')
        e = raw['engine']
        self.checks = {n for n, f in self.fn.items() if f['sink_class'] in e['check_classes']}
        self.noreturn = role('noreturn') | set(e['extra_noreturn'])
        fl = e['alloc_flags']
        self.f_zero, self.f_sleep, self.f_fail, self.f_lit = (re.compile(r'\b(?:%s)' % fl[k]) for k in ('zero', 'may_sleep', 'may_fail', 'literal'))
        self.mins = re.compile(e['bounding_calls'])
        self.transparent = re.compile(e['transparent_calls'])
        self.non_use = re.compile(e['non_use_calls'])
        self.nopad = re.compile(e['padding_free_types'])
        k = e['locks']
        self.lk, self.lk_un, self.lk_not, self.mutex, self.lk_ctx, self.handoff = (
            re.compile(k[x]) for x in ('lock', 'unlock_marker', 'not_lock', 'mutex', 'context', 'handoff'))
        self.lk_consumer = re.compile(k['consumers']) if k.get('consumers') else _NEVER
        self.lk_pair = {}
        for p in k['pairs']:
            self.lk_pair[p['lock']] = ('lock', p['group'])
            self.lk_pair[p['unlock']] = ('unlock', p['group'])
        self.lk_alias = k['aliases']
        self.fresh = re.compile(e['fresh_object'])
        self.error_return = re.compile(e['error_return'])
        self.alloc_like = re.compile(e['alloc_like'])
        t = e['taint']
        self.taint = t
        self.taint_params = [(re.compile(p['name']), re.compile(p.get('type', '')), re.compile(p['if_param']) if 'if_param' in p else None, p['label'])
                             for p in t['params']]
        self.taint_paths = set(t['paths'])
        self.clamps = t.get('clamping_calls', {})
        self.entry_like = [(re.compile(x.get('name', '')), re.compile(x['param'])) for x in e['entry_like']]
        q = raw['parser']
        self.re_attr = re.compile(q['attributes']) if q.get('attributes') else _NEVER
        self.re_attrf = re.compile(q['attribute_functions'] + r'\s*\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)') if q.get('attribute_functions') else _NEVER
        self.re_loop = re.compile(r'(?m)(?<![\w#])(%s)[ \t]*(?=\()' % q['loop_macros']) if q.get('loop_macros') else _NEVER
        self.fn_macros = [(re.compile(x['pattern']), x['name_arg']) for x in q.get('function_macros', [])]
        tops = [x['macro'].strip('^$') for x in raw['entry_points']['macros']]
        self.re_top = re.compile(r'(?m)^[ \t]*(%s)[ \t]*\(' % '|'.join(tops)) if tops else _NEVER

    def sink(self, name):
        s = self.sinks.get(name)
        if s is None and self.patterns:
            if name in self._pat:
                return self._pat[name]
            s = next((v for r, v in self.patterns if r.search(name)), None)
            self._pat[name] = s
        return s


R = None
_cache = {}


def load_rules(path=None):
    path = path or DEFAULT_RULES
    if path not in _cache:
        with open(path, encoding='utf-8') as f:
            _cache[path] = Rules(json.load(f))
    return _cache[path]


def _use(rules):
    global R
    R = rules if isinstance(rules, Rules) else load_rules(rules)


# ---------------------------------------------------------------- masking
_RE_TYPEARG = re.compile(r'(?<=[,(])(\s*)((?:(?:const|volatile|struct|union|enum|unsigned|signed)[ \t]+)*\w+[ \t]*\*+|'
                         r'(?:(?:const|volatile)[ \t]+)*(?:struct|union|enum)[ \t]+\w+|'
                         r'(?:(?:unsigned|signed)[ \t]+)?(?:int|char|long|short|unsigned|long long|bool|uint(?:8|16|32|64)_t|int(?:8|16|32|64)_t|size_t))'
                         r'(?=\s*[,)])')
_RE_COND = re.compile(r'(?m)^[ \t]*#[ \t]*(if|ifdef|ifndef|elif|else|endif)\b((?:[^\n\\]|\\[^\n]|\\\n)*)')
_RE_OPARG = re.compile(r'(?<=[,(])([ \t]*)([=!<>]=|<|>|&&?|\|\|)(?=[ \t]*[,)])')
_RE_NOARG = re.compile(r'(?<=[,(])[ \t]+(?=,)|(?<=\()[ \t]*,(?=[ \t]*\w)')
_RE_RANGE = re.compile(r'(\bcase\b[^:;\n{}]*?)\.\.\.')
_RE_ASMVOL = re.compile(r'(\b(?:__)?asm(?:__)?\s+)__volatile\b(?!__)')
_RE_SWITCH = re.compile(r'(\bswitch[ \t]+)([A-Za-z_]\w*)(?=\()')
_NW = re.compile(r'[^\n]')
_WS = re.compile(r'\s+')


def _blank(m):
    return _NW.sub(' ', m.group(0))


def _close(t, i):
    """index just past the parenthesis opened at t[i], or -1"""
    d = 0
    for j in range(i, min(len(t), i + 2000)):
        c = t[j]
        if c == '(':
            d += 1
        elif c == ')':
            d -= 1
            if d == 0:
                return j + 1
    return -1


def _foreach(m):
    t = m.string
    n = len(m.group(0))
    line = t.rfind('\n', 0, m.start()) + 1
    before = t[line:m.start()].strip()
    if n < 5 or before.startswith('#') or (before and before[-1] not in '){};:e'):
        return m.group(0)
    e = _close(t, m.end())
    if e < 0 or t[m.end():e].strip('() \t\n') == '' or t[e:e + 40].lstrip()[:1] in (';', ',', ')', '\\'):
        return m.group(0)
    return 'while' + ' ' * (n - 5)


def _typearg(m):
    t = m.string
    s = m.start()
    if t[s - 1] == '(':
        # sizeof(T), casts and parameter lists are legal C: only mask "MACRO(type, ..."
        k = m.end()
        while t[k] in ' \t\n':
            k += 1
        if t[k] != ',':
            return m.group(0)
        w = re.search(r'(\w+)[ \t]*$', t[max(0, s - 60):s - 1])
        if not w or w.group(1) in ('sizeof', 'offsetof', '__offsetof', 'if', 'while', 'return', 'typeof'):
            return m.group(0)
    return m.group(1) + re.sub(r'\W', '_', m.group(2))


def mask(t):
    """same-length text that tree-sitter-c parses better"""
    t = R.re_attrf.sub(_blank, t)
    t = R.re_attr.sub(_blank, t)
    t = R.re_loop.sub(_foreach, t)
    t = _RE_TYPEARG.sub(_typearg, t)
    t = _RE_OPARG.sub(lambda m: m.group(1) + '00'[:len(m.group(2))], t)      # ASSERT3U(a, ==, b)
    t = _RE_NOARG.sub(lambda m: '0' + ' ' * (len(m.group(0)) - 1) if ',' not in m.group(0) else ' ' * len(m.group(0)), t)
    t = _RE_RANGE.sub(r'\1 + ', t)
    t = _RE_ASMVOL.sub(r'\1volatile  ', t)
    t = _RE_SWITCH.sub(lambda m: m.group(1) + ' ' * len(m.group(2)), t)
    return t


def blank_else(t):
    """Blank conditional directives and every #else/#elif (and #if 0) branch, keeping one consistent configuration."""
    out = []
    pos = 0
    stack = []      # per level: is this branch kept
    for m in _RE_COND.finditer(t):
        kept = all(stack)
        seg = t[pos:m.start()]
        out.append(seg if kept else _NW.sub(' ', seg))
        k = m.group(1)
        if k in ('if', 'ifdef', 'ifndef'):
            stack.append(not (k == 'if' and m.group(2).strip() == '0'))
        elif k in ('elif', 'else') and stack:
            # "#if 0 ... #else": keep the else branch
            stack[-1] = (stack[-1] is False) and k == 'else'
            if not stack[-1]:
                stack[-1] = None
        elif k == 'endif' and stack:
            stack.pop()
        out.append(_NW.sub(' ', m.group(0)))
        pos = m.end()
    seg = t[pos:]
    out.append(seg if all(stack) else _NW.sub(' ', seg))
    return ''.join(out)


# ---------------------------------------------------------------- light tree
class N:
    __slots__ = ('t', 's', 'e', 'c', 'p', 'f', 'i', 'named')

    def __init__(self, t, s, e, p, f, i, named):
        self.t, self.s, self.e, self.p, self.f, self.i, self.named = t, s, e, p, f, i, named
        self.c = []

    def fld(self, name):
        for x in self.c:
            if x.f == name:
                return x
        return None

    def walk(self):
        st = [self]
        while st:
            n = st.pop()
            yield n
            if n.c:
                st.extend(reversed(n.c))


def _light(node):
    """copy a tree-sitter subtree into N objects, comments dropped; returns (root, nodes in preorder, saw_error)"""
    cur = node.walk()
    root = None
    order = []
    parent = None
    err = False
    while True:
        x = cur.node
        t = x.type
        if t != 'comment':
            n = N(t, x.start_byte, x.end_byte, parent, cur.field_name, len(parent.c) if parent else 0, x.is_named)
            if t == 'ERROR' or x.is_missing:
                err = True
            if parent is None:
                root = n
            else:
                parent.c.append(n)
            order.append(n)
            if t not in ('string_literal', 'char_literal', 'preproc_def', 'preproc_function_def') and cur.goto_first_child():
                parent = n
                continue
        while not cur.goto_next_sibling():
            if not cur.goto_parent():
                return root, order, err
            parent = parent.p
            if parent is None:
                return root, order, err


BLOCKS = {'compound_statement', 'case_statement', 'preproc_if', 'preproc_ifdef', 'preproc_else', 'preproc_elif', 'translation_unit', 'ERROR'}
EXITS = {'return_statement', 'goto_statement', 'break_statement', 'continue_statement'}
LOOPS = {'for_statement', 'while_statement', 'do_statement'}
RELOPS = {'<', '>', '<=', '>='}
_CAPS = re.compile(r'^_*[A-Z][A-Z0-9_]*$')
_ROOT = re.compile(r'^[&*(]*(\w+)')
_IDX = re.compile(r'\[[^\[\]]*\]')
_KW = {'if', 'else', 'while', 'for', 'do', 'switch', 'return', 'sizeof', 'case', 'default', 'goto', 'break', 'continue'}


# engine check id for each internal name used below; the rules file names the feature
CHECK = {
    'copyin_len_unchecked': 'copy_len_unbounded',
    'malloc_mul_unchecked': 'alloc_mul_unbounded',
    'alloc_size_tainted': 'alloc_size_tainted',
    'memcpy_len_tainted': 'copy_len_tainted',
    'index_tainted': 'index_tainted',
    'signed_len_check': 'signed_len',
    'kassert_only_bound': 'assert_only_bound',
    'malloc_nozero_copyout': 'heap_unzeroed_export',
    'struct_stack_copyout_no_bzero': 'stack_unzeroed_export',
    'drop_relock': 'drop_relock',
    'free_then_use': 'free_then_use',
    'release_then_use': 'release_then_use',
    'refcount_acquire_no_check': 'ref_unlocked',
    'double_fetch': 'double_fetch',
    'unlock_missing_on_error': 'unlock_missing',
    'loop_user_bound': 'loop_tainted_bound',
    'mbuf_stale_ptr': 'buf_stale_ptr',
    'mbuf_pullup_unchecked': 'buf_result_unchecked',
    'nowait_unchecked': 'alloc_null_unchecked',
    'copy_return_ignored': 'result_ignored',
    'sleepable_under_mutex': 'sleep_under_mutex',
    'strcpy_to_fixed': 'unbounded_str_to_fixed',
    'priv_check_present': 'check_present',
    'no_priv_check': 'check_absent',
}


class Func:
    def __init__(self, orig, root, order, base_line_of, ctx):
        self.ctx = ctx
        self.T = orig
        self.root = root
        self.order = order
        self.line = base_line_of
        self.body = root.fld('body') or root
        self.feat = {}
        self.site_feat = {}
        self._txt = {}
        self.index()

    # -- text
    def tx(self, n):
        """whitespace-free original text"""
        k = (n.s, n.e)
        v = self._txt.get(k)
        if v is None:
            v = self.T[n.s:n.e]
            if ' ' in v or '\n' in v or '\t' in v:
                v = _WS.sub('', v) if len(v) < 4000 else v[:4000]
            self._txt[k] = v
        return v

    def show(self, n, cap=200):
        v = _WS.sub(' ', self.T[n.s:n.e]).strip()
        return v if len(v) <= cap else v[:cap - 3] + '...'

    # -- facts gathered in one pass
    def index(self):
        self.calls = []       # (pos, name, args, node)
        self.assigns = []     # (pos, lhs text, rhs node, node)
        self.cmps = []        # (pos, op, left, right, in_assert, node)
        self.locals = {}      # name -> (type text, is_pointer, array node or None, has_init, node)
        self.loops = []
        self.returns = []
        self.subs = []
        self.ment = {}        # path text -> nodes, preorder
        self.fnptrs = []
        body_s = self.body.s
        for n in self.order:
            t = n.t
            if t == 'identifier':
                self.ment.setdefault(self.T[n.s:n.e], []).append(n)
            elif t == 'field_expression':
                self.ment.setdefault(self.tx(n), []).append(n)
            elif t == 'call_expression':
                f = n.fld('function')
                a = n.fld('arguments')
                if f is None or a is None:
                    continue
                while f.t == 'parenthesized_expression' and len(f.c) == 3:
                    f = f.c[1]
                if f.t == 'identifier':
                    name = self.T[f.s:f.e]
                elif f.t == 'field_expression':
                    x = f.fld('field')
                    name = '->' + self.T[x.s:x.e] if x else None
                else:
                    name = None
                if name and n.s >= body_s:
                    self.calls.append((n.s, name, [x for x in a.c if x.named], n))
            elif t == 'assignment_expression':
                l, r, o = n.fld('left'), n.fld('right'), n.fld('operator')
                if l and r:
                    self.assigns.append((n.s, self.tx(l), r, n, self.T[o.s:o.e] if o else '='))
                    if l.t == 'field_expression' and r.t in ('identifier', 'pointer_expression'):
                        x = l.fld('field')
                        self.fnptrs.append((self.T[x.s:x.e], self.tx(r).lstrip('&')))
            elif t == 'binary_expression':
                o = n.fld('operator')
                if o and o.t in ('<', '>', '<=', '>=', '==', '!='):
                    self.cmps.append((n.s, o.t, n.fld('left'), n.fld('right'), n))
            elif t == 'declaration' and n.s >= body_s:
                self._decl(n)
            elif t in LOOPS:
                self.loops.append(n)
            elif t == 'return_statement':
                self.returns.append(n)
            elif t == 'subscript_expression':
                self.subs.append(n)
        self.params = []
        self.ptypes = {}
        d = self.root.fld('declarator')
        while d is not None and d.t != 'function_declarator':
            d = d.fld('declarator') or next((x for x in d.c if 'declarator' in x.t), None)
        self.fdecl = d
        plist = d.fld('parameters') if d else None
        if plist:
            for x in plist.c:
                if x.t in ('parameter_declaration', 'variadic_parameter', 'identifier'):
                    self.params.append(self.show(x))
                    nm = self._declname(x) if x.t == 'parameter_declaration' else (self.T[x.s:x.e] if x.t == 'identifier' else None)
                    if nm:
                        self.ptypes[nm] = self.show(x)
        # K&R parameter declarations
        for x in self.root.c:
            if x.t == 'declaration' and x.s < body_s:
                for y in x.walk():
                    if y.t == 'identifier' and self.T[y.s:y.e] in self.ptypes:
                        self.ptypes[self.T[y.s:y.e]] = self.show(x)

    def _declname(self, n):
        d = n.fld('declarator')
        while d is not None:
            if d.t in ('identifier', 'field_identifier', 'type_identifier'):
                return self.T[d.s:d.e]
            d = d.fld('declarator') or next((x for x in d.c if 'declarator' in x.t or x.t == 'identifier'), None)
        return None

    def _decl(self, n):
        ty = n.fld('type')
        if ty is None:
            return
        static = any(x.t == 'storage_class_specifier' and self.T[x.s:x.e] == 'static' for x in n.c)
        for d in n.c:
            if d.f != 'declarator':
                continue
            init = None
            q = d
            if d.t == 'init_declarator':
                init = d.fld('value')
                q = d.fld('declarator')
            ptr = False
            arr = None
            while q is not None and q.t != 'identifier':
                if q.t == 'pointer_declarator':
                    ptr = True
                elif q.t == 'array_declarator':
                    arr = q
                elif q.t == 'function_declarator':
                    ptr = True
                q = q.fld('declarator') or next((x for x in q.c if 'declarator' in x.t or x.t == 'identifier'), None)
            if q is None:
                continue
            name = self.T[q.s:q.e]
            self.locals[name] = (self.show(ty), ptr, arr, init is not None or static, n)
            if init is not None:
                self.assigns.append((d.s, name, init, d, '='))

    # -- control flow approximations
    def stmt(self, n):
        """the statement containing n that sits directly in a block-like parent"""
        while n.p is not None and n.p.t not in BLOCKS:
            n = n.p
        return n

    def exits(self, s):
        t = s.t
        if t in EXITS:
            return True
        if t == 'compound_statement' or t == 'else_clause' or t == 'labeled_statement':
            return any(self.exits(x) for x in s.c if x.named)
        if t == 'switch_statement':
            b = s.fld('body')
            cs = [x for x in b.c if x.t == 'case_statement'] if b else []
            return bool(cs) and any(x.c and x.c[0].t == 'default' for x in cs) and self.exits(cs[-1]) and not any(
                y.t == 'break_statement' for x in cs for y in x.walk())
        if t == 'case_statement':
            return any(self.exits(x) for x in s.c if x.named)
        if t == 'if_statement':
            a = s.fld('alternative')
            c = s.fld('consequence')
            return bool(a and c and self.exits(a) and self.exits(c))
        if t == 'expression_statement' and s.c and s.c[0].t == 'call_expression':
            f = s.c[0].fld('function')
            return bool(f) and (self.T[f.s:f.e] in R.noreturn or self.T[f.s:f.e] in self.ctx.jumps)
        return False

    def reaches(self, a, b):
        """a before b in text: can control plausibly flow from a to b going forward"""
        anc = set()
        x = b
        while x is not None:
            anc.add(id(x))
            x = x.p
        n = a
        while n.p is not None and id(n.p) not in anc:
            if n.t in EXITS:
                return False
            if n.p.t in BLOCKS and any(self.exits(s) for s in n.p.c[n.i:] if s.named):
                return False
            n = n.p
        lca = n.p
        if lca is None:
            return True
        # child of lca holding b
        m = b
        while m.p is not lca:
            if m.p is None:
                return True
            m = m.p
        if lca.t in ('if_statement', 'conditional_expression') and n.f == 'consequence' and m.f == 'alternative':
            return False
        if lca.t.startswith('preproc') and (m.t in ('preproc_else', 'preproc_elif')):
            return False
        if lca.t in BLOCKS:
            if any(self.exits(s) for s in lca.c[n.i:m.i] if s.named):
                return False
        return True

    def enclosing_loop(self, n):
        while n is not None and n is not self.root:
            if n.t in LOOPS:
                return n
            n = n.p
        return None

    # -- expressions
    def atoms(self, n, out=None):
        """variable paths an integer expression depends on; sizeof, constants and bounded parts skipped"""
        if out is None:
            out = []
        t = n.t
        if t in ('sizeof_expression', 'type_descriptor', 'string_literal', 'number_literal', 'char_literal', 'offsetof_expression', 'alignof_expression'):
            return out
        if t == 'identifier':
            v = self.T[n.s:n.e]
            if not _CAPS.match(v):
                out.append(v)
            return out
        if t == 'pointer_expression' and n.c and n.c[0].t == '&':
            return out         # an address, not a value
        if t == 'field_expression':
            out.append(_IDX.sub('[]', self.tx(n)))
            return out
        if t == 'subscript_expression':
            out.append(_IDX.sub('[]', self.tx(n)))     # a[i].x and a[j].x count as one path
            return out
        if t == 'assignment_expression':
            return self.atoms(n.fld('right'), out)
        if t == 'call_expression':
            f = n.fld('function')
            name = self.T[f.s:f.e] if f else ''
            a = n.fld('arguments')
            if R.transparent.match(name) and a:
                for x in a.c:
                    if x.named:
                        self.atoms(x, out)
            return out
        if t == 'binary_expression':
            o = n.fld('operator')
            if o and o.t in ('&', '%', '>>') and not self.atoms(n.fld('right')):
                return out
            if o and o.t in ('<', '>', '<=', '>=', '==', '!=', '&&', '||'):
                return out
        if t == 'conditional_expression':
            return out     # usually an explicit clamp
        for x in n.c:
            if x.named:
                self.atoms(x, out)
        return out

    @staticmethod
    def root_of(path):
        m = _ROOT.match(path)
        return m.group(1) if m else path

    def in_call(self, n, names):
        while n is not None and n is not self.root:
            if n.t == 'call_expression':
                f = n.fld('function')
                if f and self.T[f.s:f.e] in names:
                    return True
            n = n.p
        return False

    def cond_of(self, n):
        """(kind, statement) when n is inside the condition of an if/loop/switch"""
        while n.p is not None and n.p is not self.root:
            if n.f == 'condition' or (n.p.t == 'for_statement' and n.f != 'body'):
                return n.p.t
            if n.t.endswith('_statement'):
                return None
            n = n.p
        return None

    def bounded(self, path, pos, depth=0):
        """'yes' runtime bound seen, 'assert' only an assertion, None nothing"""
        r = self.root_of(path)
        res = None
        for p, op, l, rr, node in self.cmps:
            if p >= pos:
                continue
            la, ra = self.atoms(l), self.atoms(rr)
            hit_l, hit_r = path in la, path in ra
            if not (hit_l or hit_r):
                continue
            other = self.tx(rr if hit_l else l)
            if op in ('==', '!=') and other in ('0', 'NULL', '-1', '0L'):
                continue
            if op in RELOPS and other in ('0', '1') and not (hit_l and hit_r):
                # sign or zero test, not an upper bound (len < 1, n > 0)
                if (hit_l and op in ('<', '<=', '>')) or (hit_r and op in ('>', '>=', '<')):
                    continue
            if self.in_call(node, R.asserts):
                res = res or 'assert'
                continue
            k = self.cond_of(node)
            if k in LOOPS:
                # "i < n" bounds i, not n
                if (hit_l and op in ('>', '>=')) or (hit_r and op in ('<', '<=')) or (hit_r and op == '!='):
                    continue
                # only inside that loop
                lp = self.enclosing_loop(node)
                if lp is not None and pos > lp.e:
                    continue
            return 'yes'
        for p, name, args, node in self.calls:
            if p >= pos:
                break
            if R.clamps.get(name) == path:
                return 'yes'
            if R.mins.match(name) and any(path in self.atoms(a) for a in args):
                asg = node
                while asg is not None and asg.t not in ('assignment_expression', 'init_declarator') and not asg.t.endswith('statement'):
                    asg = asg.p
                if asg is not None and asg.t == 'assignment_expression' and self.tx(asg.fld('left')) == path:
                    return 'yes'
            if not R.fn.get(name, {}).get('roles') and args and self.cond_of(node) == 'if_statement':
                for a in args:
                    at = self.tx(a)
                    if at == path or at == '&' + r or (at == r and path != r):
                        return 'yes'       # validator call in a condition: assume it checks
        for n in self.order:
            if n.s >= pos:
                break
            if n.t == 'switch_statement':
                c = n.fld('condition')
                if c and path in self.atoms(c):
                    return 'yes'
        # value produced from a bounded or constant expression
        last = None
        for p, lhs, rhs, node, op in self.assigns:
            if p < pos and lhs == path and op == '=' and (last is None or p > last[0]):
                last = (p, rhs, node)
        if last and depth < 3:
            at = self.atoms(last[1])
            if not at:
                if self.is_opaque(last[1]):
                    return res
                return 'yes'
            if path not in at:
                hot = [a for a in at if self.tainted(a, last[0])] or at
                if all(self.bounded(a, last[0], depth + 1) == 'yes' for a in hot):
                    return 'yes'
        return res

    def is_opaque(self, n):
        """expression whose value is an unknown call result (not a min() clamp)"""
        while n.t in ('cast_expression', 'parenthesized_expression'):
            n = n.fld('value') or next((x for x in n.c if x.named), n)
            if n is None:
                return True
        if n.t == 'call_expression':
            f = n.fld('function')
            return not (f and R.mins.match(self.T[f.s:f.e]))
        return False

    # -- taint
    def taint(self):
        roots, paths = {}, {}
        for nre, tre, cond, label in R.taint_params:
            if cond is not None and not any(cond.search(p) for p in self.params):
                continue
            for nm, ty in self.ptypes.items():
                if nre.search(nm) and tre.search(ty):
                    roots[nm] = (label, 0)
        for pos, name, args, node in self.calls:
            if name in R.taints and len(args) > R.taints[name][0]:
                d = re.sub(r'^(\((?:const)?(?:struct)?\w+\**\))+', '', self.tx(args[R.taints[name][0]]))
                src = R.taint[R.taints[name][1]]
                if re.match(r'^&[\w.\->]+$', d):
                    d = d[1:]
                    if re.match(r'^\w+$', d):
                        roots.setdefault(d, (src, pos))
                    else:
                        paths.setdefault(d, (src, pos))
                elif re.match(r'^\w+$', d):
                    roots.setdefault(d, (src, pos))
        for _ in range(3):
            changed = False
            for pos, lhs, rhs, node, op in self.assigns:
                if op != '=' or lhs in paths or lhs in roots:
                    continue
                r = rhs
                while r.t in ('cast_expression', 'parenthesized_expression'):
                    q = r.fld('value') or next((x for x in r.c if x.named and x.t != 'type_descriptor'), None)
                    if q is None:
                        break
                    r = q
                src = None
                if r.t == 'call_expression':
                    f = r.fld('function')
                    if f and self.T[f.s:f.e] in R.wire_ptr:
                        src = (R.taint['packet_label'], pos)
                if r.t == 'identifier' and self.T[r.s:r.e] in roots:
                    src = roots[self.T[r.s:r.e]]
                    if re.match(r'^\w+$', lhs):
                        roots[lhs] = (src[0], pos)
                        changed = True
                        continue
                if src is None:
                    for a in self.atoms(rhs):
                        z = self._taint_src(a, roots, paths)
                        if z:
                            src = z
                            break
                    if src and re.match(r'^[\w.\->]+$', lhs):
                        paths[lhs] = (src[0], pos)
                        changed = True
                    continue
                if re.match(r'^\w+$', lhs):
                    roots[lhs] = (src[0], pos)
                    changed = True
            if not changed:
                break
        self.troots, self.tpaths = roots, paths

    def _taint_src(self, path, roots, paths):
        if path in paths:
            return paths[path]
        if path in R.taint_paths:
            return (R.taint['path_label'], 0)
        r = self.root_of(path)
        if r in roots:
            if path == r and (r in self.ptypes and '*' in self.ptypes[r] or r in self.locals and self.locals[r][1]):
                return None       # the pointer itself
            return roots[r]
        return None

    def tainted(self, path, pos):
        z = self._taint_src(path, self.troots, self.tpaths)
        if not z or z[1] > pos:
            return None
        last = None
        for p, lhs, rhs, node, op in self.assigns:
            if lhs == path and op == '=' and p < pos and (last is None or p > last[0]):
                last = (p, rhs)
        if last and last[0] > z[1] and not any(self._taint_src(a, self.troots, self.tpaths) for a in self.atoms(last[1])):
            return None
        return z[0]

    # -- recording
    def add(self, name, node, call=None):
        name = R.feature.get(CHECK[name])
        if name is None:
            return
        ln = self.line(node.s)
        self.feat.setdefault(name, [])
        if ln not in self.feat[name]:
            self.feat[name].append(ln)
        if call is not None:
            self.site_feat.setdefault(id(call), set()).add(name)

    # -- features
    def features(self):
        self.taint()
        C = self.calls
        T = self.tx
        names = {c[1] for c in C}
        mallocs = []
        for pos, name, args, node in C:
            if name in R.alloc_size and len(args) > R.alloc_size[name]:
                mallocs.append((pos, T(args[R.alloc_size[name]]), node))
            elif name in R.alloc_array and len(args) > 1:
                mallocs.append((pos, T(args[0]) + '*' + T(args[1]), node))
            elif name in R.alloc_item and len(args) > R.alloc_item[name]:
                mallocs.append((pos, T(args[R.alloc_item[name]]), node))
            elif R.sink(name) is None and R.alloc_like.search(name):
                mallocs.append((pos, ','.join(T(a) for a in args), node))
        # follow one assignment: size = len + 1; malloc(size)
        for i, (pos, sz, node) in enumerate(mallocs):
            extra = [T(rhs) for p, lhs, rhs, _, _ in self.assigns if p < pos and lhs in sz and rhs is not node]
            mallocs[i] = (pos, ','.join([sz] + extra[-3:]), node)
        self.mallocs = mallocs

        def external(a):
            r = self.root_of(a)
            return a in self.ptypes or '->' in a or '.' in a or r in self.ptypes

        for pos, name, args, node in C:
            # ---- lengths
            if name in R.copyin_len and len(args) > R.copyin_len[name]:
                ln = args[R.copyin_len[name]]
                at = [a for a in self.atoms(ln)]
                bad = [a for a in at if self.bounded(a, pos) is None and (self.tainted(a, pos) or external(a))]
                if at and bad and len(bad) == len(at) and not (all(a in self.ptypes for a in at) and T(args[R.fn[name]['kernel_arg']]) in self.ptypes):
                    lt = T(ln)
                    if not any(p < pos and (lt in s or any(a in s for a in at)) for p, s, _ in mallocs) and not self._size_of_dst_ok(args[R.fn[name]['kernel_arg']], pos, at):
                        self.add('copyin_len_unchecked', node, node)
            if name in R.copy_len and len(args) > R.copy_len[name]:
                ln = args[R.copy_len[name]]
                at = self.atoms(ln)
                tn = [a for a in at if self.tainted(a, pos) and self.bounded(a, pos) is None]
                if tn and not any(p < pos and any(a in s for a in tn) for p, s, _ in mallocs):
                    self.add('memcpy_len_tainted', node, node)
                if at and any(self.bounded(a, pos) == 'assert' for a in at):
                    self.add('kassert_only_bound', node, node)
            if name in R.alloc_size and len(args) > R.alloc_size[name]:
                sz = args[R.alloc_size[name]]
                for m in sz.walk():
                    if m.t == 'binary_expression' and m.fld('operator') and m.fld('operator').t == '*':
                        at = self.atoms(m)
                        if any((a in self.ptypes or self.tainted(a, pos)) and self.bounded(a, pos) is None for a in at):
                            self.add('malloc_mul_unchecked', node, node)
                            break
                at = self.atoms(sz)
                if any(self.tainted(a, pos) and self.bounded(a, pos) is None for a in at):
                    self.add('alloc_size_tainted', node, node)
            if name in R.copyin_len or name in R.copy_len or name in R.alloc_size:
                ix = R.copyin_len.get(name, R.copy_len.get(name, R.alloc_size.get(name)))
                if len(args) > ix:
                    self._signed(args[ix], pos, node)
            # ---- ignored results
            if name in R.must_check and node.p.t == 'expression_statement':
                self.add('copy_return_ignored', node, node)
            if (name in R.unbounded_str or name in R.unbounded_fmt) and args and args[0].t == 'identifier':
                l = self.locals.get(T(args[0]))
                if l and l[2] is not None and len(args) > 1:
                    if name in R.unbounded_str and args[1].t not in ('string_literal', 'concatenated_string') and not _CAPS.match(T(args[1])):
                        self.add('strcpy_to_fixed', node, node)
                    elif name in R.unbounded_fmt and re.search(r'%-?s', T(args[1])):
                        self.add('strcpy_to_fixed', node, node)
        self._copyout()
        self._frees()
        self._fetch()
        self._locks()
        self._loops()
        self._index()
        self._mbuf()
        self._nowait()
        self._refs(names)
        if names & R.checks:
            for p, n, _, nd in C:
                if n in R.checks:
                    self.add('priv_check_present', nd, nd)
        elif self.entry_like():
            self.add('no_priv_check', self.root)

    def entry_like(self):
        return any(n.search(self.name) and any(q.search(p) for p in self.params) for n, q in R.entry_like)

    def _size_of_dst_ok(self, dst, pos, at):
        # destination pointer handed out together with the length (e.g. sbuf, uma item): cannot tell
        d = T = self.tx(dst)
        for p, lhs, rhs, node, op in self.assigns:
            if p < pos and lhs == d and any(a in self.tx(rhs) for a in at):
                return True
        return False

    def _signed(self, ln, pos, node):
        x = ln
        while x.t == 'parenthesized_expression':
            x = x.c[1]
        if x.t != 'identifier':
            return
        v = self.tx(x)
        ty = self.ptypes.get(v) or (self.locals[v][0] if v in self.locals and not self.locals[v][1] and not self.locals[v][2] else None)
        if not ty or not re.match(r'^(const )?(int|short|long|int\d+_t|ssize_t)\b', ty) or '*' in ty or not self.tainted(v, pos):
            return
        upper = False
        for p, op, l, r, nd in self.cmps:
            if p >= pos or self.in_call(nd, R.asserts):
                continue
            lt, rt = self.tx(l), self.tx(r)
            if v not in (lt, rt):
                continue
            other = rt if v == lt else lt
            if other in ('0', '1') or 'sizeof' in other or '(unsigned' in lt + rt or '(u_int' in lt + rt or '(size_t' in lt + rt:
                return
            if op in ('==', '!='):
                return
            if (v == lt and op in ('<', '<=')) or (v == rt and op in ('>', '>=')):
                return       # has some lower-bound comparison
            if any(self.tainted(a, p) for a in self.atoms(r if v == lt else l)):
                return
            upper = True
        if upper:
            self.add('signed_len_check', node, node)

    def _copyout(self):
        T = self.tx
        for pos, name, args, node in self.calls:
            if name not in R.copyout_src or len(args) <= R.copyout_src[name]:
                continue
            s = args[R.copyout_src[name]]
            while s.t in ('cast_expression', 'parenthesized_expression'):
                q = s.fld('value') or next((x for x in s.c if x.named and x.t != 'type_descriptor'), None)
                if q is None:
                    break
                s = q
            st = T(s)
            if st.startswith('&') and re.match(r'^&\w+$', st):
                v = st[1:]
                l = self.locals.get(v)
                if not l or l[1] or l[2] is not None or l[3]:
                    continue
                if not re.match(r'^(const )?(struct|union) ', l[0]) or R.nopad.search(l[0]):
                    continue
                if self._filled(v, pos):
                    continue
                self.add('struct_stack_copyout_no_bzero', node, node)
            elif re.match(r'^[\w.\->]+$', st):
                for mp, mname, margs, mnode in self.calls:
                    if mp >= pos or mname not in R.alloc_plain:
                        continue
                    a = mnode.p
                    while a is not None and a.t in ('cast_expression', 'parenthesized_expression'):
                        a = a.p
                    if a is None or not (a.t == 'assignment_expression' and T(a.fld('left')) == st or
                                         a.t == 'init_declarator' and T(a.fld('declarator')).lstrip('*') == st):
                        continue
                    if R.f_zero.search(T(mnode)) or not self.reaches(mnode, node):
                        continue
                    if not any(R.f_lit.search(T(x)) for x in margs[R.fn[mname].get('flags_arg', -1):][:1]):     # flags held in a variable
                        continue
                    if self._filled(st, pos, after=mp, ptr=True):
                        continue
                    self.add('malloc_nozero_copyout', node, node)
                    break

    def _filled(self, v, pos, after=0, ptr=False):
        """is object v wholly initialised, or handed to something that may fill it, before pos"""
        T = self.tx
        pre = '' if ptr else '&'
        for p, name, args, node in self.calls:
            if p >= pos or p <= after or (name in R.copyout_src or name in R.free) or name in R.asserts:
                continue
            for a in args:
                at = T(a)
                at = re.sub(r'^(\([\w*]+\))+', '', at)
                if not ptr and at.startswith('&' + v + '.'):
                    return True
                if at == pre + v or at.startswith(pre + v + '+') or (ptr and at == '&' + v) or (not ptr and at == v):
                    return True
                if ptr and at.startswith(('&' + v + '[', '&' + v + '->', v + '->', v + '[')) and self.enclosing_loop(node):
                    return True
        for p, lhs, rhs, node, op in self.assigns:
            if after < p < pos and (lhs == v and not ptr or lhs == '*' + v):
                return True
            if after < p < pos and (T(rhs) in (v, '&' + v) or T(rhs).startswith(('&' + v + '[', v + '+'))) and re.match(r'^\w+$', lhs):
                return True       # aliased: filled through another pointer, cannot tell
            if ptr and after < p < pos and lhs.startswith(v + '[') and self.enclosing_loop(node):
                return True
        return False

    def _first_uses(self, stmtnode, path, limit=60):
        """walk statements that follow in the same block, then in enclosing blocks; yield mentions of path in order"""
        n = stmtnode
        steps = 0
        while n is not None and n is not self.root:
            par = n.p
            if par is None:
                return
            if par.t in BLOCKS:
                for s in par.c[n.i + 1:]:
                    if not s.named:
                        continue
                    if s.t in ('preproc_else', 'preproc_elif'):
                        break
                    steps += 1
                    if steps > limit:
                        return
                    for x in s.walk():
                        if x.t in ('identifier', 'field_expression') and not self.in_sizeof(x) and x.f != 'declarator' and self.tx(x) == path:
                            yield x
                    if self.exits(s):
                        return
                if par.t == 'case_statement':
                    return
            elif par.t in LOOPS:
                return            # next iteration usually reassigns: do not guess
            n = par

    def in_sizeof(self, n):
        while n is not None and not n.t.endswith('statement'):
            if n.t == 'sizeof_expression':
                return True
            n = n.p
        return False

    def _use_kind(self, x):
        """assign | addr | deref | arg | test | other"""
        p = x.p
        while p.t == 'parenthesized_expression' or p.t == 'cast_expression':
            x, p = p, p.p
            if p.t == 'while_statement' and not self.T.startswith('while', p.s):
                return 'assign'    # loop macro with one argument
        if p.t == 'comma_expression':
            q = p
            while q.p.t in ('comma_expression', 'parenthesized_expression'):
                q = q.p
            if q.p.t == 'while_statement' and not self.T.startswith('while', q.p.s) and x.s <= q.s + 1:
                return 'assign'    # FOREACH(var, ...) sets var first
        if p.t == 'assignment_expression' and x.f == 'left':
            return 'assign'
        if p.t == 'init_declarator' and x.f == 'declarator':
            return 'assign'
        if p.t == 'field_expression' and x.f == 'argument':
            op = p.fld('operator')
            return 'deref' if op and op.t == '->' else 'other'
        if p.t == 'pointer_expression':
            o = p.c[0].t
            return 'addr' if o == '&' else 'deref'
        if p.t == 'subscript_expression' and x.f == 'argument':
            return 'deref'
        if p.t == 'argument_list':
            f = p.p.fld('function') if p.p else None
            nm = self.T[f.s:f.e] if f else ''
            if R.non_use.search(nm):
                return 'other'
            return 'arg'
        if p.t in ('binary_expression', 'unary_expression', 'if_statement', 'while_statement'):
            return 'test'
        return 'other'

    def _frees(self):
        for table, feat in ((R.free, 'free_then_use'), (R.release, 'release_then_use')):
            for pos, name, args, node in self.calls:
                if name not in table or len(args) <= table[name]:
                    continue
                a = args[table[name]]
                while a.t in ('cast_expression', 'parenthesized_expression'):
                    a = a.fld('value') or next((x for x in a.c if x.named and x.t != 'type_descriptor'), a.c[0])
                path = self.tx(a)
                if a.t not in ('identifier', 'field_expression') or _CAPS.match(path):
                    continue
                s = node.p
                if s.t == 'cast_expression':
                    s = s.p
                if s.t != 'expression_statement':
                    continue          # "m = m_free(m)" and friends
                root = self.root_of(path)
                bases = {root} if a.t == 'field_expression' else set()
                redefined = [p for p, lhs, _, _, _ in self.assigns if p > pos and lhs in bases]
                for u in self._first_uses(s, path):
                    if redefined and u.s > min(redefined):
                        break
                    k = self._use_kind(u)
                    if k in ('assign', 'addr'):
                        break
                    if k == 'deref' or (k == 'arg' and feat == 'free_then_use'):
                        # a call that receives the base object may have replaced the field
                        if bases and any(pos < p < u.s and any(self.tx(z) in bases for z in ar) for p, _, ar, _ in self.calls):
                            break
                        if not self.reaches(node, u):
                            break
                        self.add(feat, u, node)
                        break
                    if k == 'test':
                        break

    def _fetch(self):
        seen = {}
        for pos, name, args, node in self.calls:
            if name not in R.user_fetch or len(args) <= R.user_fetch[name]:
                continue
            si = R.user_fetch[name]
            src = re.sub(r'^(\([\w*]+\))+', '', self.tx(args[si]))
            if not self.atoms(args[si]) and args[si].t != 'pointer_expression':
                continue
            for p0, n0, a0 in seen.get(src, []):
                if not self.reaches(n0, node):
                    continue
                r = self.root_of(src)
                # address changed in between
                if any(p0 < p < pos and lhs in (r, src) for p, lhs, _, _, _ in self.assigns):
                    continue
                if any(p0 <= p < pos and self.tx(z) in ('&' + src, '&' + r) for p, _, ar, _ in self.calls for z in ar) and '->' not in src and '&' not in src:
                    continue
                if any(p0 < x.s < pos and x.p.t == 'update_expression' for x in self.ment.get(r, [])):
                    continue
                self.add('double_fetch', node, node)
                break
            seen.setdefault(src, []).append((pos, node, name))

    def lock_op(self, name, args):
        """('lock'|'unlock', key) or None"""
        if name.startswith('->'):
            return None
        if name in R.lk_pair and args:
            k, g = R.lk_pair[name]
            return k, (g, self.tx(args[0]))
        bare = R.lk_un.sub('', name)
        if not R.lk.search(name) or R.lk_not.search(bare):
            return None
        un = bare != name
        bare = bare.lower()
        key = (R.lk_alias.get(bare, bare), ','.join(self.tx(a) for a in args[:1]))
        return ('unlock' if un else 'lock'), key

    def _locks(self):
        ops = []
        for pos, name, args, node in self.calls:
            o = self.lock_op(name, args)
            if o and node.p.t == 'expression_statement':
                ops.append((pos, o[0], o[1], node, name))
        self.lock_ops = ops
        if not ops:
            return
        # drop_relock: same straight path, no exit between
        for i, (pos, k, key, node, name) in enumerate(ops):
            if k != 'unlock':
                continue
            for p2, k2, key2, n2, nm2 in ops[i + 1:]:
                if key2 != key:
                    continue
                if k2 == 'lock' and self.reaches(node, n2) and self.enclosing_loop(node) is self.enclosing_loop(n2):
                    st = self.stmt(node)
                    # the relock must be unconditional from the drop: its block encloses the drop
                    blk = self.stmt(n2).p
                    x = node
                    while x is not None and x is not blk:
                        x = x.p
                    if x is blk:
                        self.add('drop_relock', n2, node)
                break
        # unlock_missing_on_error, sleepable_under_mutex
        for i, (pos, k, key, node, name) in enumerate(ops):
            if k != 'lock':
                continue
            later = [o for o in ops[i + 1:] if o[2] == key and o[1] == 'unlock']
            if not later:
                continue
            held_on_entry = next(o for o in ops if o[2] == key)[1] == 'unlock'
            s = self.stmt(node)
            if s.p is None or s is not node.p:
                continue          # conditional lock
            for sib in s.p.c[s.i + 1:]:
                if not sib.named:
                    continue
                inside = [o for o in ops if sib.s <= o[0] < sib.e and o[2] == key]
                if R.mutex.match(name):
                    for p3, nm3, ar3, nd3 in self.calls:
                        if sib.s <= p3 < sib.e and not self._guarded(nm3, p3) and self.reaches(node, nd3) and not any(
                                o[1] == 'unlock' and pos < o[0] < p3 and self.reaches(o[3], nd3) for o in ops if o[2] == key) and (nm3 in R.sleeps or
                                                  nm3 in R.alloc_any and any(R.f_sleep.search(self.tx(z)) for z in ar3)):
                            self.add('sleepable_under_mutex', nd3, nd3)
                if any(self.stmt(o[3]) is sib or o[1] == 'unlock' and self.stmt(o[3]).p is s.p for o in inside):
                    break
                for r in self.returns:
                    if not (sib.s <= r.s < sib.e) or r is sib:
                        continue
                    if held_on_entry or not self._error_return(r) or not self.reaches(node, r):
                        continue
                    if any(pos < p4 < r.e and (R.lk_consumer.search(nm4) or key[0] in self.ctx.unlockers().get(nm4, ())) for p4, nm4, _, _ in self.calls):
                        continue
                    # any unlock-like or handing-off call, or jump, before the return in that branch
                    if any(o[0] < r.s and o[1] == 'unlock' and self.reaches(o[3], r) for o in ops if o[0] > pos):
                        continue
                    if any(sib.s <= p4 < r.e and self.reaches(nd4, r) and
                           R.handoff.search(nm4)
                           for p4, nm4, _, nd4 in self.calls):
                        continue
                    self.add('unlock_missing_on_error', r, node)
                if self.exits(sib):
                    break

    def _error_return(self, r):
        v = [x for x in r.c if x.named]
        return not v or bool(R.error_return.match(self.tx(v[0]).strip('()')))

    def _guarded(self, name, pos):
        g = R.fn.get(name, {}).get('sleep_guard')
        return bool(g) and any(n == g and p < pos for p, n, _, _ in self.calls)

    def _loops(self):
        for lp in self.loops:
            if not re.match(r'(for|while|do)\b', self.T[lp.s:lp.s + 6]):
                continue
            c = lp.fld('condition')
            if c is None:
                continue
            for x in c.walk():
                if x.t == 'binary_expression' and x.fld('operator') and x.fld('operator').t in ('<', '<=', '>', '>=', '!='):
                    op = x.fld('operator').t
                    side = x.fld('left') if op in ('>', '>=') else x.fld('right')
                    for a in self.atoms(side):
                        if self.tainted(a, x.s) and self.bounded(a, lp.s) is None :
                            self.add('loop_user_bound', lp)

    def _index(self):
        seen = set()
        for sb in self.subs:
            ix = sb.fld('index')
            if ix is None:
                continue
            for a in self.atoms(ix):
                if a not in self.ptypes and not self.tainted(a, sb.s):
                    continue
                b = self.bounded(a, sb.s)
                if b == 'assert' and a not in seen and not self.in_call(sb, R.asserts):
                    seen.add(a)
                    self.add('kassert_only_bound', sb)
                elif b is None and self.tainted(a, sb.s):
                    self.add('index_tainted', sb)

    def _mbuf(self):
        ptrs = {}
        for pos, lhs, rhs, node, op in self.assigns:
            m = re.match(r'^(?:\([\w*]+\))*(\w+)\((\w+)', self.tx(rhs))
            if m and m.group(1) in R.buf_ptr and re.match(r'^\w+$', lhs):
                ptrs.setdefault(lhs, []).append((pos, m.group(2)))
        for pos, name, args, node in self.calls:
            if name not in R.buf_move and name not in R.buf_nullable or not args:
                continue
            m = self.tx(args[0])
            a = node.p
            while a.t in ('cast_expression', 'parenthesized_expression'):
                a = a.p
            res = self.tx(a.fld('left')) if a.t == 'assignment_expression' else m if name in R.buf_inplace else None
            if res and name in R.buf_nullable and not any(R.f_sleep.search(self.tx(z)) for z in args):
                st = self.stmt(node)
                inner = [x for x in st.walk() if x.s > node.e and x.t in ('identifier', 'field_expression') and self.tx(x) == res]
                follow = iter(inner) if inner else self._first_uses(st, res)
                in_cond = self.cond_of(node) is not None
                if not in_cond:
                    u = next(follow, None)
                    if u is not None and self._use_kind(u) in ('deref', 'arg') and u.s > node.e:
                        self.add('mbuf_pullup_unchecked', u, node)
            for v, defs in ptrs.items() if name in R.buf_move else ():
                if not any(p < pos and mm == m for p, mm in defs):
                    continue
                st = self.stmt(node)
                for u in self._first_uses(st, v):
                    k = self._use_kind(u)
                    if k in ('assign', 'addr'):
                        break
                    if k in ('deref', 'arg'):
                        d = [p for p, lhs, _, _, _ in self.assigns if lhs == v and node.s < p < u.s]
                        df = [q for p, lhs, _, q, _ in self.assigns if lhs == v and p < pos]
                        if not d and any(self.reaches(q, node) for q in df) and self.reaches(node, u):
                            self.add('mbuf_stale_ptr', u, node)
                        break

    def _nowait(self):
        for pos, name, args, node in self.calls:
            if name not in R.alloc_any or not any(R.f_fail.search(self.tx(z)) for z in args):
                continue
            a = node.p
            while a.t in ('cast_expression', 'parenthesized_expression'):
                a = a.p
            v = self.tx(a.fld('left')) if a.t == 'assignment_expression' else self.tx(a.fld('declarator')).lstrip('*') if a.t == 'init_declarator' else None
            if not v or self.cond_of(node):
                continue
            u = next(self._first_uses(self.stmt(node), v), None)
            if u is not None and self._use_kind(u) == 'deref':
                # "a->b" is a deref of a; && guards were classified as test already
                self.add('nowait_unchecked', u, node)

    def _refs(self, names):
        if any(R.lk_ctx.search(n) for n in names):
            return
        for pos, name, args, node in self.calls:
            if name not in R.ref_acquire or not args:
                continue
            m = re.match(r'^&(\w+)->', self.tx(args[0]))
            if not m or m.group(1) in self.ptypes:
                continue
            v = m.group(1)
            srcs = [rhs for p, lhs, rhs, _, _ in self.assigns if lhs == v and p < pos]
            if not srcs or any(R.fresh.search(self.tx(r)) for r in srcs):
                continue
            if any(set(self.atoms(r)) & set(self.ptypes) and not re.search(r'->|\(', self.tx(r)) for r in srcs):
                continue
            self.add('refcount_acquire_no_check', node, node)

    # -- shape
    def shape(self):
        toks = []
        callees = {id(c[3].fld('function')) for c in self.calls}
        for n in self.body.walk():
            if n.c and n.t not in ('string_literal', 'char_literal'):
                continue
            t = n.t
            if t == 'identifier':
                toks.append(self.T[n.s:n.e] if id(n) in callees or _CAPS.match(self.T[n.s:n.e]) else 'V')
            elif t in ('type_identifier', 'primitive_type'):
                toks.append('T')
            elif t == 'field_identifier':
                toks.append('F')
            elif t in ('string_literal', 'number_literal', 'char_literal'):
                toks.append(t[0].upper())
            elif t in ('{', '}', ';', ','):
                continue
            else:
                toks.append(t)
        k = SHAPE_K
        if len(toks) < k:
            return ['%08x' % zlib.crc32(' '.join(toks).encode())] if toks else []
        hs = {zlib.crc32(' '.join(toks[i:i + k]).encode('latin-1', 'replace')) for i in range(len(toks) - k + 1)}
        return ['%08x' % h for h in sorted(hs)[:SHAPE_MAX]]


# ---------------------------------------------------------------- extraction
def _u8(s):
    return s if s.isascii() else s.encode('latin-1', 'replace').decode('utf-8', 'replace')


def _fname(orig, node):
    d = node.child_by_field_name('declarator')
    while d is not None and d.type != 'function_declarator':
        d = d.child_by_field_name('declarator') or next((x for x in d.named_children if 'declarator' in x.type), None)
    # innermost declarator: "int (foo)(void)" and functions returning function pointers
    while d is not None and d.type != 'identifier':
        d = d.child_by_field_name('declarator') or next((x for x in d.named_children if 'declarator' in x.type or x.type == 'identifier'), None)
    return orig[d.start_byte:d.end_byte] if d is not None else None


def _collect(node, out):
    """function_definition nodes, looking through preprocessor and ERROR containers"""
    st = [node]
    while st:
        n = st.pop()
        t = n.type
        if t == 'function_definition':
            out.append(n)
        elif t in ('translation_unit', 'ERROR', 'linkage_specification', 'declaration_list') or t.startswith('preproc_if') or t in ('preproc_else', 'preproc_elif', 'preproc_elifdef'):
            st.extend(n.children)


_RE_HEAD = re.compile(r'(?m)^\{')


def expected(t):
    """KNF heuristic used to count losses: a '{' in column 0 whose preceding code ends a parameter list.
    returns [(offset of '{', offset of name, name)]"""
    out = []
    for m in _RE_HEAD.finditer(t):
        e = m.start()
        head = t[max(0, e - 3000):e]
        # drop trailing comments and preprocessor lines
        h = re.sub(r'/\*.*?\*/', lambda x: ' ' * len(x.group(0)), head, flags=re.S)
        h = re.sub(r'(?m)^[ \t]*#.*$', lambda x: ' ' * len(x.group(0)), h)
        s = h.rstrip()
        if not s.endswith(')'):
            continue
        d = 0
        i = len(s) - 1
        while i >= 0:
            if s[i] == ')':
                d += 1
            elif s[i] == '(':
                d -= 1
                if d == 0:
                    break
            i -= 1
        if i <= 0:
            continue
        w = re.search(r'(\w+)\s*$', s[:i])
        if not w or w.group(1) in _KW:
            continue
        out.append((e, max(0, e - 3000) + w.start(1), w.group(1)))
    return out


def _end_of(t, brace):
    """offset past the '}' in column 0 that closes a KNF function body"""
    m = re.compile(r'(?m)^\}').search(t, brace)
    return m.end() if m else -1


def _starts(b):
    s = [0]
    s.extend(m.end() for m in re.finditer('\n', b))
    return s


class _Ctx:
    """facts about the whole file that a single function cannot see"""

    def __init__(self, t):
        self.t = t
        self.jumps = {m.group(1) for m in _RE_JUMPMAC.finditer(t) if not re.search(r'\bif\b', m.group(2)) and re.search(r'\b(goto|return)\b', m.group(2))}
        self._un = None

    def unlockers(self):
        """function name -> normalised lock names it releases somewhere"""
        if self._un is None:
            self._un = {}
            for brace, _, nm in expected(self.t):
                e = _end_of(self.t, brace)
                u = {R.lk_un.sub('', x).lower() for x in _RE_CALLEE.findall(self.t, brace, e if e > 0 else brace) if R.lk_un.search(x)}
                if u:
                    self._un.setdefault(nm, set()).update(R.lk_alias.get(x, x) for x in u)
        return self._un


_RE_JUMPMAC = re.compile(r'(?m)^[ \t]*#[ \t]*define[ \t]+(\w+)(\((?:[^\n\\]|\\[^\n]|\\\n)*)')
_RE_CALLEE = re.compile(r'\b([A-Za-z_]\w*)[ \t]*\(')


class _Lines:
    def __init__(self, t):
        self.s = _starts(t)
        self.ctx = _Ctx(t)

    def __call__(self, off):
        return bisect_right(self.s, off)


_WORD = re.compile(r'^\w+$')
_OPS = {'binary_expression', 'unary_expression', 'assignment_expression', 'update_expression', 'pointer_expression', 'field_expression'}
_LEAFY = {'string_literal', 'char_literal'}


def _sexpr(orig, root, lines):
    out = []
    st = [(root, 0)]
    first = True
    while st:
        x = st.pop()
        if x is None:
            out.append(')')
            continue
        n, pl = x
        ln = lines(n.s)
        out.append('(' if first else ' (')
        first = False
        out.append(n.t if ln == pl else '%s:%d' % (n.t, ln))
        kids = [c for c in n.c if c.named] if n.t not in _LEAFY else []
        if n.t in _OPS:
            for c in n.c:
                if not c.named and c.t not in '()':
                    out.append(' "%s"' % c.t)
                    break
        if not kids:
            v = _u8(orig[n.s:n.e])
            if n.t not in ('compound_statement', 'argument_list', 'parameter_list', 'break_statement', 'continue_statement', 'return_statement', 'initializer_list',
                           'expression_statement'):
                out.append(' ' + (v if _WORD.match(v) else json.dumps(v, ensure_ascii=False)))
            out.append(')')
            continue
        st.append(None)
        st.extend((c, ln) for c in reversed(kids))
    return ''.join(out)


def _mk(orig, node, name, lines, parse, shift=0, floor=0, want_ast=False):
    root, order, err = _light(node)
    if shift:
        for n in order:
            n.s = max(floor, n.s + shift)
            n.e += shift
    f = Func(orig, root, order, lines, lines.ctx)
    f.name = name
    if parse == 'ok' and err:
        parse = 'error'
    f.features()
    sites = []
    sinks, classes = [], []
    for pos, nm, args, nd in f.calls:
        s = R.sink(nm)
        st = f.stmt(nd)
        rec = {'callee': _u8(nm), 'line': lines(pos), 'args': [_u8(f.show(a)) for a in args], 'sink_class': s[0] if s else None}
        if s:
            rec['why'] = s[1]
            rec['col'] = pos - lines.s[rec['line'] - 1] + 1
            rec['features'] = sorted(f.site_feat.get(id(nd), ()))
            # the enclosing statement, or only its head when the call is in a condition
            x = nd
            while x.p is not None and x.p is not st.p and not x.t.endswith('statement') and x.t != 'declaration':
                x = x.p
            end = x.e
            if x.t in ('if_statement', 'while_statement', 'for_statement', 'switch_statement', 'do_statement'):
                b = x.fld('consequence') or x.fld('body')
                if b is not None and b.s > nd.s:
                    end = b.s
            rec['snippet'] = _u8(_WS.sub(' ', orig[x.s:min(end, x.s + 600)]).strip())
            if nm not in sinks:
                sinks.append(nm)
            if s[0] not in classes:
                classes.append(s[0])
        sites.append(rec)
    e = root.e
    r = {'name': _u8(name), 'line': lines(root.s), 'end_line': lines(max(root.s, e - 1)),
            'signature': _u8(_WS.sub(' ', orig[root.s:f.body.s]).strip()) if f.body is not root else '',
            'params': [_u8(p) for p in f.params if p != 'void'],
            'code': _u8(orig[root.s:e]), 'calls': sorted({_u8(c[1]) for c in f.calls}), 'sinks': sinks, 'sink_classes': classes,
            'features': sorted(f.feat), 'feature_at': ['%s:%d' % (k, l) for k in sorted(f.feat) for l in f.feat[k]],
            'shape': f.shape(), 'call_sites': sites, 'parse': parse, 'fnptrs': f.fnptrs,
            'static': bool(re.search(r'\bstatic\b', orig[root.s:f.body.s])), '_s': root.s, '_e': e}
    if want_ast:
        r['ast'] = _sexpr(orig, root, lines)
    return r


_Q_INIT = tree_sitter.Query(LANG, '(initializer_pair designator: (field_designator (field_identifier) @f) value: (_) @v) @p')


def _inits(orig, tree):
    out = []
    for _, cap in tree_sitter.QueryCursor(_Q_INIT).matches(tree.root_node):
        v = cap['v'][0]
        x = orig[v.start_byte:v.end_byte]
        if len(x) < 100:
            x = re.sub(r'^(\([^()]*\))?\s*&?\s*', '', x)
            if re.match(r'^[A-Za-z_]\w*$', x) and not _CAPS.match(x):
                f = cap['f'][0]
                out.append((orig[f.start_byte:f.end_byte], x))
    return out


_RE_MAYBE = re.compile(r'\)[^;{}()]{0,400}\{')


def parse_file(text, path="", rules=None, want_ast=False):
    _use(rules)
    if isinstance(text, bytes):
        orig = text.decode('latin-1')
    else:
        orig = text.encode('utf-8', 'surrogateescape').decode('latin-1')
    stats = {'expected': 0, 'error': 0, 'recovered': 0, 'lost': []}
    if not _RE_MAYBE.search(orig):
        return [], stats, []
    old = sys.getrecursionlimit()
    if old < 5000:
        sys.setrecursionlimit(5000)
    lines = _Lines(orig)
    masked = mask(orig)
    tree = _PARSER.parse(masked.encode('latin-1'))
    got = []          # (s, e, name, node, has_error)
    nodes = []
    _collect(tree.root_node, nodes)
    for n in nodes:
        nm = _fname(orig, n)
        if nm and nm not in _KW and re.match(r'^\w+$', nm):
            got.append((n.start_byte, n.end_byte, nm, n, n.has_error, 'ok'))
    inits = _inits(orig, tree)
    exp = expected(orig)
    stats['expected'] = len(exp)
    tree2 = None
    if tree.root_node.has_error and '#' in orig:
        m2 = blank_else(masked)
        if m2 != masked:
            tree2 = _PARSER.parse(m2.encode('latin-1'))
            nodes = []
            _collect(tree2.root_node, nodes)
            alt = []
            for n in nodes:
                nm = _fname(orig, n)
                if nm and nm not in _KW and re.match(r'^\w+$', nm) and not n.has_error:
                    alt.append((n.start_byte, n.end_byte, nm, n, False, 'ok'))
            for a in alt:
                over = [g for g in got if g[0] < a[1] and a[0] < g[1]]
                if not over:
                    got.append(a)
                elif all(g[4] for g in over):
                    got = [g for g in got if g not in over] + [a]
        else:
            m2 = masked
    else:
        m2 = masked
    out = []
    # functions the KNF heuristic sees but the tree lacks, or that swallowed several others
    names_at = [(e, s, nm) for e, s, nm in exp]
    bad = set()
    for g in got:
        inside = [x for x in names_at if g[0] <= x[0] < g[1]]
        if len(inside) > 1:
            bad.add(g[:3])
    got = [g for g in got if g[:3] not in bad]
    extra = []
    for brace, s, nm in exp:
        if any(g[0] <= brace < g[1] for g in got):
            g = next(g for g in got if g[0] <= brace < g[1])
            if not g[4]:
                continue
        e = _end_of(orig, brace)
        if e < 0:
            stats['lost'].append([nm, lines(brace)])
            continue
        # start at the return type on the previous line when there is one
        ls = orig.rfind('\n', 0, s) + 1
        if ls == s and s > 1:
            prev = orig.rfind('\n', 0, ls - 1) + 1
            pl = orig[prev:ls - 1]
            if re.match(r'^[A-Za-z_][\w \t*]*(/\*.*\*/)?\s*$', pl):
                ls = prev
        best = None
        for src in (masked, m2, blank_else(masked[ls:e]).join(['', '']) if m2 is masked else None):
            if src is None:
                continue
            seg = src[ls:e] if len(src) == len(masked) else src
            for pre in ('', 'int '):
                tr = _PARSER.parse((pre + seg).encode('latin-1'))
                ns = []
                _collect(tr.root_node, ns)
                ns = [n for n in ns if n.end_byte - n.start_byte > 0.8 * (e - max(ls, s))]
                if ns and (best is None or best[0].has_error and not ns[0].has_error):
                    best = (ns[0], ls - len(pre), tr)
                if best and not best[0].has_error:
                    break
            if best and not best[0].has_error:
                break
        over = [g for g in got if g[0] <= brace < g[1]]
        if best is None:
            if not over:
                stats['lost'].append([nm, lines(brace)])
            continue
        if over and best[0].has_error:
            continue
        got = [g for g in got if g not in over]
        extra.append((best[0], best[1], nm, ls))
    for s, e, nm, n, err, kind in got:
        try:
            out.append(_mk(orig, n, nm, lines, 'ok', want_ast=want_ast))
        except RecursionError:
            stats['lost'].append([nm, lines(s)])
    for n, shift, nm, ls in extra:
        r = _mk(orig, n, _dbname(orig, ls, nm), lines, 'recovered', shift, ls, want_ast)
        out.append(r)
        stats['recovered'] += 1
    stats['error'] = sum(1 for r in out if r['parse'] == 'error')
    out.sort(key=lambda r: r['_s'])
    for m in R.re_top.finditer(orig):
        e = _close(orig, m.end() - 1)
        if e > 0:
            a = [x.strip() for x in _split(orig[m.end():e - 1])]
            inits.append(('@' + m.group(1), a))
    return out, stats, inits


def _dbname(orig, start, nm):
    for r, k in R.fn_macros:
        if r.match(nm):
            i = orig.find('(', start)
            e = _close(orig, i) if i >= 0 else -1
            a = [x.strip() for x in _split(orig[i + 1:e - 1])] if e > 0 else []
            if len(a) > k and re.match(r'^\w+$', a[k]):
                return a[k]
    return nm


def _split(s):
    out, d, cur = [], 0, []
    for ch in s:
        if ch in '([{':
            d += 1
        elif ch in ')]}':
            d -= 1
        if ch == ',' and d == 0:
            out.append(''.join(cur))
            cur = []
        else:
            cur.append(ch)
    out.append(''.join(cur))
    return out


def functions(text, path="", rules=None):
    r, _, _ = parse_file(text, path, rules)
    for x in r:
        x.pop('_s', None)
        x.pop('_e', None)
    return r


def ast(text, path="", rules=None):
    r, _, _ = parse_file(text, path, rules, True)
    return '\n'.join(x['ast'] for x in r)


if __name__ == '__main__':
    for p in sys.argv[1:]:
        fs, st, ini = parse_file(open(p, 'rb').read(), p)
        print(p, len(fs), json.dumps(st))
        for x in fs:
            print('  %5d-%-5d %-32s %s %s' % (x['line'], x['end_line'], x['name'], x['parse'], ' '.join(x['feature_at'])))
