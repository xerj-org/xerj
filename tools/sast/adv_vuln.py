#!/usr/bin/env python3
"""data/fbsd-vuln.ndjson: one record per kernel function changed by an advisory's fix, with the code before and after.

The fix is the one pinned in the lock. Functions, calls, features and shapes come from tools/castlib.py.
added_guards is a comparison of the two syntax trees (conditions, calls, initialisers), never a guess; it is still
a syntactic fact, not proof that the guard is what closed the hole."""
import os,sys; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from adv_lib import *
import difflib
from concurrent.futures import ProcessPoolExecutor
import adv_fetch as F
CAP=32000
CFILE=re.compile(r'\.(c|h|m|cc|cpp|y|l)$')
# ---- guards -------------------------------------------------------------------
LOCK=re.compile(r'^(?!.*(?:assert|init|destroy|owned|clock|block))(?:\w*(?:lock|LOCK)(?:_\w+)?|[sx]_?x?(?:lock|unlock)\w*|\w+_(?:enter|exit)|splx|spl(?:net|bio|high|vm|imp|tty|clock)|vn_start_write|vn_finished_write|vm_page_x?busy_acquire|sbwait|cv_wait\w*)$')
LOCKN=re.compile(r'lock|LOCK|epoch|critical|^spl|vn_(start|finished)_write|busy_acquire|rangelock|sx_x|cv_wait|sbwait')
ZERO={'bzero','memset','explicit_bzero','__builtin_bzero','__builtin_memset','clrbuf','bus_space_set_region_1','vm_page_zero','pmap_zero_page','arc4rand'}
REF=re.compile(r'^(refcount_\w+|cr(?:hold|free|get|copy)\w*|vref\w*|vrele\w*|vput|vhold\w*|vdrop\w*|vget\w*|fhold\w*|fdrop\w*|fget\w*|soref|sorele|\w+_(?:ref|rele|hold|unhold|drop|addref|release|acquire)(?:_\w+)?|PHOLD|_PHOLD|PRELE|_PRELE|pr(?:ison)?_(?:hold|free)\w*|ifa_(?:ref|free)|if_(?:ref|rele)\w*|\w+_(?:REF|UNREF|ADDREF|REMREF|RELE|HOLD))$')
PRIV=re.compile(r'^(priv_check\w*|suser\w*|securelevel_g[te]|p_can\w+|cr_can\w+|cr_seeother\w*|prison_(?:check|priv|allow|flag|local|remote|if|saddrsel)\w*|jailed\w*|vaccess\w*|VOP_ACCESSX?|cap_(?:check|rights|ioctl|fcntl)\w*|CAP_\w+|IN_CAPABILITY_MODE|groupmember|mac_\w+_check\w*|p_trespass|CHECKIO|p_canioctl|netlink_check\w*|nlp_has_priv|ifnet_check\w*)$')
ASSERT=re.compile(r'^(KASSERT|MPASS\d?|VNASSERT|VNPASS|\w*_ASSERT\w*|\w+_assert\w*|ASSERT|VERIFY\w*|CTASSERT|_Static_assert)$')
OVF=re.compile(r'^(mallocarray\w*|reallocarray|__builtin_\w+_overflow|WOULD_OVERFLOW|howmany_overflow)$')
MIN=re.compile(r'^(min|MIN|imin|umin|ulmin|lmin|qmin|omin|szmin|ummin|nitems|strlcpy|strlcat|snprintf|strnlen|m_pullup|m_unshare|copyinstr)$')
FREEISH=re.compile(r'^(free|zfree|m_freem?|uma_zfree\w*|contigfree|callout_(?:drain|stop)|taskqueue_drain\w*|cv_broadcast|wakeup|epoch_\w*(?:wait|call|drain)\w*|knlist_\w+|seldrain|funsetown)$')
def tnorm(n): return re.sub(r'\s+',' ',re.sub(r'/\*.*?\*/|//[^\n]*',' ',n.text.decode('utf-8','replace'),flags=re.S)).strip()
def unparen(n):
    while n.type=='parenthesized_expression' and n.named_child_count: n=n.named_children[0] if n.named_children[0].type!='comment' else n.named_children[-1]
    return n
def leaves(n):
    n=unparen(n)
    if n.type=='binary_expression' and n.child_by_field_name('operator').type in('&&','||'):
        return leaves(n.child_by_field_name('left'))+leaves(n.child_by_field_name('right'))
    return [n]
def cond_kind(n):
    t=tnorm(n); calls=[c for c in walk(n) if c.type=='call_expression']; names=[tnorm(c.child_by_field_name('function')) for c in calls]
    if any(PRIV.match(x) for x in names) or re.search(r'\bcr_uid\b|\bcr_ruid\b|P_SUGID|P2_NOTRACE|PRIV_\w+|\bjailed\(|securelevel',t): return 'priv-check'
    if n.type=='binary_expression':
        op=n.child_by_field_name('operator').type
        if op in('<','>','<=','>='):
            z=tnorm(n.child_by_field_name('right')); return 'bounds-check' if z not in('0',) or op in('<','<=') else 'value-check'
        if op in('==','!=') and tnorm(n.child_by_field_name('right')) in('NULL','0','nullptr') and tnorm(n.child_by_field_name('right'))=='NULL': return 'null-check'
        if re.search(r'\berror\b|\berr\b|\bret\b',t) : return 'error-check'
        if op=='&' or (op in('==','!=') and unparen(n.child_by_field_name('left')).type=='binary_expression' and unparen(n.child_by_field_name('left')).child_by_field_name('operator').type=='&'): return 'flag-check'
    if re.fullmatch(r'!?\(?(error|err|ret|rv|rc)\)?',t): return 'error-check'
    if n.type=='unary_expression' and re.fullmatch(r'![\w.>\-\[\]]+',t): return 'null-or-flag-check'
    return 'value-check'
def walk(n):
    st=[n]
    while st:
        x=st.pop(); yield x; st.extend(reversed(x.children))
def guards(code):
    """Counter of (kind,text) facts in one function"""
    import castlib
    c=collections.Counter()
    if not code: return c
    src=castlib.mask(code) if isinstance(code,str) else code
    if isinstance(src,tuple): src=src[0]
    tree=castlib._PARSER.parse(src.encode('utf-8','replace') if isinstance(src,str) else src)
    for n in walk(tree.root_node):
        if n.type in('if_statement','while_statement','do_statement','for_statement','conditional_expression'):
            q=n.child_by_field_name('condition')
            if q is None: continue
            for l in leaves(q):
                t=tnorm(l)
                if t and len(t)<=300: c[(cond_kind(l) if n.type!='for_statement' else 'loop-bound',t)]+=1
        elif n.type=='call_expression':
            f=tnorm(n.child_by_field_name('function')); t=tnorm(n)
            if len(t)>300: t=t[:297]+'...'
            k='assert' if ASSERT.match(f) else 'overflow-check' if OVF.match(f) else 'zeroing' if f in ZERO else 'priv-check' if PRIV.match(f) else 'refcount' if REF.match(f) else 'locking' if LOCKN.search(f) and LOCK.match(f) else 'bounded-op' if MIN.match(f) else 'release-order' if FREEISH.match(f) else ''
            if k: c[(k,t)]+=1
            if re.search(r'\bM_ZERO\b',t) and f not in ZERO: c[('zeroing',f+'(... M_ZERO)')]+=1
        elif n.type=='init_declarator':
            v=n.child_by_field_name('value')
            if v is not None and v.type=='initializer_list' and re.fullmatch(r'\{\s*0?\s*,?\s*\}',tnorm(v)): c[('zeroing',tnorm(n))]+=1
    return c
def added(before,after,diff):
    """guards with more occurrences after than before; plus lock/ref/zero/free calls that only changed place"""
    a,b=guards(before),guards(after); plus=[re.sub(r'\s+',' ',l[1:]).strip() for l in diff.split('\n') if l[:1]=='+' and l[:3]!='+++']; out=[]
    for (k,t),v in b.items():
        if v>a.get((k,t),0):
            if k=='release-order' and any(z[0]==k and z[1].split('(')[0]==t.split('(')[0] for z in a): continue
            out.append(k+': '+t)
        elif k in('locking','refcount','zeroing','priv-check','release-order') and any(t in p for p in plus): out.append('moved '+k+': '+t)
    return sorted(set(out))
# ---- functions changed ------------------------------------------------------------
def bare(code): return re.sub(r'\s+','',re.sub(r'/\*.*?\*/|//[^\n]*','',code,flags=re.S))
def udiff(a,b,p,n=3): return '\n'.join(difflib.unified_diff(a.split('\n'),b.split('\n'),'a/'+p,'b/'+p,lineterm='',n=n))
def calls_of(code):
    import castlib
    t=castlib._PARSER.parse(castlib.mask(code).encode('utf-8','replace'))
    return sorted({tnorm(n.child_by_field_name('function')) for n in walk(t.root_node) if n.type=='call_expression' and n.child_by_field_name('function').type=='identifier'})
def by_layout(text,have):
    """functions castlib could not parse (mostly macro-heavy old code): BSD layout, name at column 0, body between ^{ and ^}"""
    L=text.split('\n'); out=[]
    for i,l in enumerate(L):
        if l.rstrip()!='{': continue
        nm=None
        for j in range(i-1,max(-1,i-40),-1):
            if L[j][:1] in('}','{'): break
            m=re.match(r'^(?:(?:static|inline|int|void|struct|const|u_\w+|unsigned|\w+_t)\b[\w\s*]*?[\s*])?(\w+)\s*\(',L[j])
            if m and not re.match(r'^(if|for|while|switch|return|sizeof)$',m[1]): nm=(m[1],j); break
        if not nm or nm[0] in have or nm[0].isupper(): continue
        e=next((k for k in range(i+1,len(L)) if L[k][:1]=='}'),None)
        if e is None: continue
        j=nm[1]
        while j>0 and L[j-1].strip() and L[j-1][:1] not in('#','}','/',' ','\t') and not L[j-1].rstrip().endswith((';','*/')): j-=1
        code='\n'.join(L[j:e+1]); out.append(dict(name=nm[0],line=j+1,end_line=e+1,signature=re.sub(r'\s+',' ',' '.join(L[j:i])).strip()[:500],code=code,calls=calls_of(code),features=[],sink_classes=[],shape=[],layout=True))
    return out
def table(text,path):
    import castlib
    d={}; k=collections.Counter(); fs=castlib.functions(text,path)
    for f in fs+by_layout(text,{f['name'] for f in fs}): d[(f['name'],k[f['name']])]=f; k[f['name']]+=1
    return d
def nokw(t): return re.sub(r'\$(Id|FreeBSD|NetBSD|OpenBSD|KAME)\b:[^$\n]*\$',r'$\1$',t)
def rec(path,name,line,cb,ca,diff,fb,fa,change,partial,commit,src,base=''):
    cut=len(cb)>CAP or len(ca)>CAP or len(diff)>CAP; g=[] if partial and not(fb or fa) else added(cb or base,ca,diff)
    return dict(path=path,name=name,line=line,change=change,partial=partial,parse='text' if (fb or fa or {}).get('layout') else 'hunk' if partial else 'ast',fix_commit=commit,source=src,signature=(fb or fa or {}).get('signature',''),
        code_before=cb[:CAP],code_after=ca[:CAP],diff=diff[:CAP],truncated=cut,calls_before=sorted((fb or {}).get('calls',[])),calls_after=sorted((fa or {}).get('calls',[])),
        calls_added=sorted(set((fa or {}).get('calls',[]))-set((fb or {}).get('calls',[]))) if fb and fa else [],
        added_guards=g,guard_kinds=sorted({x.split(': ')[0] for x in g}),features_before=sorted((fb or {}).get('features',[])),features_after=sorted((fa or {}).get('features',[])),
        sink_classes_before=sorted((fb or {}).get('sink_classes',[])),shape_before=(fb or {}).get('shape',[]))
def compare(t):
    """(advisory, path, before, after, commit, source) -> records"""
    i,path,a,b,commit,src=t; out=[]; a,b=nokw(a),nokw(b)
    if CFILE.search(path):
        fa,fb=table(a,path) if a else {},table(b,path) if b else {}
        # a new function is often code moved out of another one: only guards absent from the old code count as added
        old='\n'.join(f['code'] for k,f in fa.items() if k not in fb or bare(f['code'])!=bare(fb[k]['code']))
        for k in sorted(set(fa)|set(fb),key=lambda k:((fb.get(k) or fa.get(k))['line'],k)):
            x,y=fa.get(k),fb.get(k); cb,ca=(x or {}).get('code',''),(y or {}).get('code','')
            if bare(cb)==bare(ca): continue
            out.append(rec(path,k[0],(x or y)['line'],cb,ca,udiff(cb,ca,path),x,y,'modified' if x and y else 'added' if y else 'removed',False,commit,src,'' if x else old))
        if not(a and b) and len(out)>60: out=[]           # a whole file came or went: not a fix of its functions
    if not out:                                         # macros, structs, tables, assembly, makefiles: keep the hunks
        d=udiff(a or '',b or '',path,8)
        if len(d)>4*CAP or not d or bare(a)==bare(b): return i,out
        m=re.search(r'^@@ -(\d+)',d,re.M); L=[l for l in d.split('\n') if l[:3] not in('---','+++') and l[:2]!='@@']
        out.append(rec(path,'(file scope)',int(m[1]) if m else 1,'\n'.join(l[1:] for l in L if l[:1]!='+'),'\n'.join(l[1:] for l in L if l[:1]!='-'),d,None,None,'file-scope',True,commit,src))
    return i,out
def hunk_records(i,x,src):
    """no base file at all: the function name comes from the hunk header or the hunk text"""
    out=[]
    for h in x['hunks']:
        name=''
        for l in h['old']+[h['ctx']]:
            m=re.match(r'^(\w+)\(',l)
            if m: name=m[1]; break
        if not name:
            m=re.search(r'(\w+)\s*\(',h['ctx']); name=m[1] if m else '(unknown)'
        out.append(rec(x['path'],name,h['start'],'\n'.join(h['old']),'\n'.join(h['new']),'\n'.join(h['text']),None,None,'hunk',True,'',src))
    return i,out
def analyze(adv,lock):
    """{advisory: [records]} for every advisory whose fix touches sys/, plus {advisory: all fixed files}"""
    import adv_resolve as RS
    files={}; work=[]; need=[]; part=[]
    for r in adv:
        i=r['_id']; e=lock[i]; fs=set()
        for q in e.get('commits',[]):
            ch=[c for c in useful(changed(q['hash'])) if 'paths' not in q or c[1] in q['paths']]
            if not ch: sys.exit(f"{i}: commit {q['hash']} is missing from --src or changes nothing; is the clone complete?")
            fs|={c[1] for c in ch}
            for c in ch:
                if c[1].startswith('sys/'): work.append((i,c[1],c[2],c[3],q['hash'],q.get('via',e['method']))); need+=c[2:]
        PF=[]
        if e.get('base') or e['method']=='patch':
            PF=RS.patch_files(r,e); fs|={x['path'] for x in PF}
            for z in e.get('base',[]):
                o=re.findall(r'\b[0-9a-f]{40}\b',gtxt('ls-tree',z['commit'],z['path']))[0]; need.append(o)
                work.append((i,z['path'],o,[x for x in PF if x['path']==z['path']],z['commit'],'patch-on-base'))
            done={z['path'] for z in e.get('base',[])}|{c[1] for c in work if c[0]==i}; seen=set()
            for x in PF:
                if x['path'].startswith('sys/') and x['path'] not in done and x['path'] not in seen: seen.add(x['path']); part.append((i,x))
        if not fs and r['category']!='ports': fs|={c['path'] for c in r['corrected'] if c.get('path') and not NOISE.search(c['path'])}
        files[i]=sorted(fs)
    left=fetch_blobs(need)
    if left: sys.exit(f'{len(left)} blobs could not be fetched')
    B=blobs(need); jobs=[]
    for i,p,o,n,c,s in work:
        a=B.get(o,'')
        if isinstance(n,list):
            b=next((t for t in (RS.apply(a,x['hunks']) for x in n) if t is not None),None)
            if b is None: sys.exit(f'{i}: patch no longer applies to {p}')
        else: b=B.get(n,'')
        jobs.append((i,p,a,b,c,s))
    out=collections.defaultdict(list)
    with ProcessPoolExecutor(6) as ex:
        for i,rs in ex.map(compare,jobs,chunksize=4): out[i]+=rs
    for i,x in part: out[i]+=hunk_records(i,x,'patch')[1]
    for i,rs in out.items():
        k=collections.Counter()
        for x in rs:                                    # the same function can be fixed by two commits
            b=f"{i}:{x['path']}:{x['name']}"; k[b]+=1; x['_id']=b+(f"#{k[b]}" if k[b]>1 else '')
    return out,files
def main():
    import adv_build; adv_build.build(args(__doc__.split('\n')[0]),('vuln',))
if __name__=='__main__': main()
