"""Lane adv shared code: arguments, git access, advisory text parser, patch parser.

Advisory and patch text is DATA: it is matched with regular expressions and never executed.
All paths come from arguments; the defaults are relative to this script's parent directory.
"""
import os,re,sys,glob,json,hashlib,argparse,subprocess,collections
BASE=os.path.expanduser('~/.xerj-sast/freebsd')  # sast.py's work directory
class A: pass
P=A()                                   # the paths in use, filled by args()
def args(desc,extra=None,argv=None):
    ap=argparse.ArgumentParser(description=desc,formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    j=lambda *x:os.path.join(BASE,*x)
    ap.add_argument('--src',default=j('src'),help='blobless clone of freebsd-src (read only: the checkout is never changed)')
    ap.add_argument('--advisories',default=j('advisories'),help='directory of .asc files')
    ap.add_argument('--patches',default=j('patches'),help='directory of downloaded .patch files')
    ap.add_argument('--rules',default=os.path.join(os.path.dirname(os.path.abspath(__file__)),'rules'),help='directory with freebsd-bug-classes.json and the lock file')
    ap.add_argument('--out',default=j('data'),help='directory for the ndjson files')
    ap.add_argument('--cache',default=j('cache'),help='scratch, safe to delete')
    ap.add_argument('--allow-changed',action='store_true',help='build even though an input differs from the lock (still reported)')
    if extra: extra(ap)
    a=ap.parse_args(argv); P.__dict__.update(a.__dict__)
    P.lock=os.path.join(P.rules,'freebsd-advisories.lock.json'); P.classes=os.path.join(P.rules,'freebsd-bug-classes.json')
    P.notes=os.path.join(P.cache,'adv_notes.git'); os.makedirs(P.cache,exist_ok=True); os.makedirs(P.out,exist_ok=True)
    return a
def sha(b): return hashlib.sha256(b).hexdigest()
def fsha(p):
    with open(p,'rb') as f: return sha(f.read())
def load_lock():
    return json.load(open(P.lock,encoding='utf-8')) if os.path.exists(P.lock) else {'version':1,'advisories':{}}
def idkey(i):
    """chronological sort key: SA-96:01 < SA-00:01 < SA-26:103"""
    m=re.match(r'SA-(\d\d):(\d+)',i); y=int(m[1]); return ((1900 if y>50 else 2000)+y,int(m[2]),i)
def write_atomic(path,text):
    t=path+'.adv_tmp'
    with open(t,'w',encoding='utf-8',newline='\n') as f: f.write(text)
    os.replace(t,path)
def write_lock(l):
    l['advisories']={k:l['advisories'][k] for k in sorted(l['advisories'],key=idkey)}
    write_atomic(P.lock,json.dumps(l,indent=1,ensure_ascii=False,sort_keys=False)+'\n')
def write_ndjson(name,docs):
    p=os.path.join(P.out,name); write_atomic(p,''.join(json.dumps(d,ensure_ascii=False,separators=(',',':'))+'\n' for d in docs))
    print(f'{name}: {len(docs)} docs sha256 {fsha(p)}'); return p

# ---- git -------------------------------------------------------------------
Z='0'*40
def git(*a,inp=None,repo=None,lazy=False):
    env=dict(os.environ,LC_ALL='C'); 
    if not lazy: env['GIT_NO_LAZY_FETCH']='1'
    return subprocess.run(['git','-C',repo or P.src,*a],input=inp,capture_output=True,env=env)
def gtxt(*a,**k): return git(*a,**k).stdout.decode('utf-8','replace')
_ch={}
def changed(h):
    """[[status,path,old_oid,new_oid]] against the first parent; reads trees only, never blobs"""
    if h in _ch: return _ch[h]
    par=gtxt('rev-list','--no-walk','--parents',h).split()[1:]
    out=[]
    for l in gtxt('diff-tree','-r','--no-renames','--raw','--abbrev=40',*((par[0],h) if par else ('--root','--no-commit-id',h))).split('\n'):
        m=re.match(r':\d+ \d+ (\w+) (\w+) (\w)\t(.*)$',l)
        if m: out.append([m[3],m[4],m[1],m[2]])
    _ch[h]=out; return out
NOISE=re.compile(r'(^|/)(UPDATING|newvers\.sh)$')
def useful(ch): return [c for c in ch if not NOISE.search(c[1])]
def missing(oids):
    oids=[o for o in dict.fromkeys(oids) if o!=Z]
    return [l.split()[0] for l in gtxt('cat-file','--batch-check',inp='\n'.join(oids).encode()).split('\n') if l.endswith(' missing')] if oids else []
def fetch_blobs(oids):
    """one fetch per 2000 objects instead of one round trip per blob; adds objects only, no refs, no checkout"""
    m=missing(oids)
    if m: print(f'fetching {len(m)} blobs',flush=True)
    for i in range(0,len(m),2000):
        p=git('-c','fetch.negotiationAlgorithm=noop','fetch','origin','--no-tags','--no-write-fetch-head','--recurse-submodules=no','--filter=blob:none','--stdin',inp=('\n'.join(m[i:i+2000])+'\n').encode(),lazy=True)
        if p.returncode: print('fetch error:',p.stderr.decode('utf-8','replace')[-300:],flush=True)
    return missing(m)
def blobs(oids):
    """{oid: text} for blobs already present"""
    oids=[o for o in dict.fromkeys(oids) if o!=Z]
    if not oids: return {}
    b=git('cat-file','--batch',inp='\n'.join(oids).encode()).stdout; pos=0; out={}
    for o in oids:
        nl=b.index(b'\n',pos); h=b[pos:nl].split()
        if h[-1]==b'missing': pos=nl+1; continue
        n=int(h[2]); raw=b[nl+1:nl+1+n]; pos=nl+n+2
        try: out[o]=raw.decode('utf-8')
        except UnicodeDecodeError: out[o]=raw.decode('latin-1')
    return out

# ---- patches ----------------------------------------------------------------
def norm_ws(l): return re.sub(r'\$(?:FreeBSD|Id)\b[^$]*\$','$FreeBSD$',re.sub(r'\s+','',l))    # RCS keywords are expanded in patches, not in git
def parse_patch(t):
    """unified and context diffs, also when indented inside an advisory ->
    [{'raw':path,'hunks':[{'start','ctx','old':[],'new':[],'text'}]}]"""
    L=t.replace('\r','').split('\n'); out=[]; idx=rcs=''; i=0; n=len(L)
    def strip(l,ind): return l[ind:] if l[:ind].strip()=='' else l
    while i<n:
        l=L[i]; x=l.strip()
        m=re.match(r'(?:Index:|diff --git a/)\s*(\S+)',x)
        if m: idx,rcs=m[1],''
        m=re.match(r'RCS file: (\S+?),v$',x)
        if m: rcs=re.sub(r'^.*?/ncvs/(?:src/)?|^.*/cvs/(?:src/)?','',m[1])
        m=re.match(r'^(\s*)--- (\S+)',l); m2=re.match(r'^(\s*)\*\*\* (\S+)',l)
        if m and i+1<n and re.match(r'^\s*\+\+\+ \S',L[i+1]):
            ind=len(m[1]); new=L[i+1].split()[1]; old=m[2]
            e={'raw':rcs or (idx if '/' in idx else '') or (new if new!='/dev/null' else old),'hunks':[]}; i+=2
            if e['raw'].startswith(('a/','b/')): e['raw']=e['raw'][2:]
            while i<n:
                h=re.match(r'^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@ ?(.*)',strip(L[i],ind))
                if not h:
                    if L[i].strip()=='' and i+1<n and strip(L[i+1],ind).startswith('@@ -'): i+=1; continue
                    break
                a,b=int(h[2] or 1),int(h[4] or 1); H={'start':int(h[1]),'nstart':int(h[3]),'ctx':h[5],'old':[],'new':[],'text':[strip(L[i],ind)]}; i+=1
                while i<n and (a>0 or b>0):
                    s=strip(L[i],ind); c=s[:1]
                    if c=='-': H['old'].append(s[1:]); a-=1
                    elif c=='+': H['new'].append(s[1:]); b-=1
                    elif c in(' ','\t',''): v=s[1:] if c==' ' else s; H['old'].append(v); H['new'].append(v); a-=1; b-=1
                    elif c=='\\': pass
                    else: break
                    H['text'].append(s); i+=1
                e['hunks'].append(H)
            out.append(e); continue
        if m2 and i+1<n and re.match(r'^\s*--- \S',L[i+1]):
            ind=len(m2[1]); new=L[i+1].split()[1]; e={'raw':rcs or (idx if '/' in idx else '') or new,'hunks':[]}; i+=2
            while i<n and strip(L[i],ind).startswith('*******'):
                i+=1; H={'start':0,'nstart':0,'ctx':'','old':[],'new':[],'text':[]}; sect=None; got={'old':[],'new':[]}
                while i<n:
                    s=strip(L[i],ind)
                    q=re.match(r'^(\*\*\*|---) (\d+)(?:,\d+)? (\*{4}|-{4})',s)
                    if q: sect='old' if q[1]=='***' else 'new'; H['start' if sect=='old' else 'nstart']=int(q[2]); H['text'].append(s); i+=1; continue
                    if sect and re.match(r'^[!+-] ',s+' '): got[sect].append(s); H['text'].append(s); i+=1; continue
                    if sect and s.strip()=='' and not re.match(r'^(\s|[!+-] |--- \d|\*{3})',strip(L[i+1],ind) if i+1<n else ''): break
                    if sect and re.match(r'^(\s|$)',s): got[sect].append(s if s[:2]=='  ' else '  '+s); H['text'].append(s); i+=1; continue
                    break
                o,w=got['old'],got['new']            # an omitted side equals the other side's context lines
                H['old']=[z[2:] for z in o] if o else [z[2:] for z in w if z[0]==' ']
                H['new']=[z[2:] for z in w] if w else [z[2:] for z in o if z[0]==' ']
                e['hunks'].append(H)
            out.append(e); continue
        i+=1
    return [e for e in out if e['hunks']]
def pm_lines(e):
    """multiset of added/removed lines of one patched file, whitespace-insensitive"""
    c=collections.Counter()
    for h in e['hunks']:
        o=collections.Counter(norm_ws(x) for x in h['old']); w=collections.Counter(norm_ws(x) for x in h['new'])
        for k,v in (o-w).items(): c['-'+k]+=v
        for k,v in (w-o).items(): c['+'+k]+=v
    for k in('+','-'): c.pop(k,None)
    return c

# ---- advisory text -------------------------------------------------------------
HDR=re.compile(r'^(Topic|Category|Modules?|Announced|Reissued|Revised|Credits?|Affects|Corrected|CVE Name|CVE|CVE Names|FreeBSD only|Vendor status|Patches|Source|Bugtraq Id|Reference|Special [Nn]ote|Notes?|NOTE|Obtained from)[ \t]*:[ \t]*(.*)$')
SEC=re.compile(r'^ {0,3}(0|[IVX]+)\.[ \t]+(\S.*?)\s*$')
SECNAMES={'background':'background','problem description':'problem','impact':'impact','workaround':'workaround','workarounds':'workaround',
 'solution':'solution','solution(s)':'solution','correction details':'correction','references':'references','revision history':'revision','patch':'patch'}
CVE=re.compile(r'\b(?:CVE|CAN)-(\d{4}-\d{4,})\b')
CAT_N={'port':'ports','core and ports':'core, ports','core/ports':'core, ports','core,ports':'core, ports'}

def adv_files(): return sorted(glob.glob(os.path.join(glob.escape(P.advisories),"FreeBSD-SA-*.asc")),key=lambda p:idkey(os.path.basename(p)[8:-4]))
def clean(t):
    t=t.replace('\r','')
    t=re.sub(r'\A.*?-----BEGIN PGP SIGNED MESSAGE-----\n(?:\w+:[^\n]*\n)*\n','',t,count=1,flags=re.S)
    t=re.sub(r'-----BEGIN PGP SIGNATURE-----.*\Z','',t,flags=re.S)
    return re.sub(r'(?m)^- (?=-)','',t)          # PGP dash-escaping
def squeeze(s): return re.sub(r'\n{3,}','\n\n','\n'.join(l.strip() for l in s.split('\n'))).strip()

def parse_text(path):
    fn=os.path.basename(path)[:-4]; m=re.match(r'FreeBSD-(SA-(\d\d):(\d+)(?:\.(.*))?)$',fn)
    _id=m.group(1); yy=int(m.group(2)); year=1900+yy if yy>50 else 2000+yy
    raw=open(path,encoding='utf-8',errors='replace').read(); t=clean(raw)
    lines=t.split('\n'); hdr={}; cur=None; secs={}; sec=None; i=0
    for l in lines:
        s=SEC.match(l)
        if s and s.group(2).lower().rstrip('.') in SECNAMES:
            sec=SECNAMES[s.group(2).lower().rstrip('.')]; secs.setdefault(sec,[]); cur=None; continue
        if sec is None:
            h=HDR.match(l)
            if h: cur=h.group(1).lower(); hdr.setdefault(cur,[]).append(h.group(2))
            elif l.startswith('===') or not l.strip() or re.match(r'^For general information',l): cur=None
            elif cur and re.match(r'^[ \t]+\S',l): hdr[cur].append(l.strip())
        else: secs[sec].append(l)
    # two advisories omit a header keyword; recover the orphaned continuation lines
    if 'corrected' not in hdr:
        mv=[l for l in hdr.get('affects',[]) if re.match(r'\d{4}-\d\d-\d\d ',l)]
        if mv: hdr['corrected']=mv; hdr['affects']=[l for l in hdr['affects'] if l not in mv]
    if 'affects' not in hdr:
        for k in list(hdr):
            mv=[l for l in hdr[k] if re.match(r'All supported versions',l)]
            if mv: hdr['affects']=mv; hdr[k]=[l for l in hdr[k] if l not in mv]; break
    secs={k:'\n'.join(v) for k,v in secs.items()}
    one=lambda k:re.sub(r'\s+',' ',' '.join(hdr.get(k,[]))).strip()
    cat=one('category').lower(); cat=CAT_N.get(cat,cat)
    ann=one('announced'); d=re.search(r'(\d{4})[-/](\d\d?)[-/](\d\d?)',ann)
    corr=parse_corrections(secs.get('correction','')+'\n'+secs.get('solution',''),yy)
    dates=[]
    for l in hdr.get('corrected',[]):
        x=re.search(r'(\d{4})[-/](\d\d?)[-/](\d\d?)(?:\s+(\d\d:\d\d(?::\d\d)?))?',l)
        b=re.search(r'\(([^,()]+?)(?:,\s*([^)]*))?\)',l)
        dates.append({'date':f"{x[1]}-{int(x[2]):02d}-{int(x[3]):02d}"+(f" {x[4]}" if x[4] else '') if x else '',
                      'branch':normbranch(b[1]) if b else '','release':(b[2] or '').strip() if b else '','text':l})
    urls=[]
    for u in re.findall(r'(?:https?|ftp)://[^\s<>"\']+',t):
        u=u.rstrip('.,;)')
        if re.search(r'/patches/',u) and not u.endswith(('.asc','.sig','/')): 
            if u not in urls: urls.append(u)
    cves=[]
    cvesrc=' '.join(hdr.get('cve name',[])+hdr.get('cve',[])+hdr.get('cve names',[]))
    scope=cvesrc if CVE.search(cvesrc) else t
    for x in CVE.findall(scope):
        c='CVE-'+x
        if c not in cves: cves.append(c)
    return dict(_id=_id,file=os.path.basename(path),year=year,title=one('topic'),category=cat,
        module=one('module') or one('modules') or (m.group(4) or ''),announced=f"{d[1]}-{int(d[2]):02d}-{int(d[3]):02d}" if d else '',
        credits=one('credits') or one('credit'),cve=cves,affects=one('affects'),background=squeeze(secs.get('background','')),
        problem=squeeze(secs.get('problem','')),impact=squeeze(secs.get('impact','')),
        corrected=corr,corrected_dates=dates,patch_urls=urls,_text=t,_inline=bool(parse_patch(t)))

def normbranch(b):
    b=b.strip().strip('/'); 
    m=re.match(r'RELENG_(\d+)_(\d+)(?:_(\d+))?(?:_RELEASE)?$',b)
    if m: return f"releng/{m[1]}.{m[2]}"+(f".{m[3]}" if m[3] else '')
    m=re.match(r'RELENG_(\d+)$',b)
    if m: return f"stable/{m[1]}"
    if b.upper() in('HEAD','CURRENT','MAIN','HEAD/') or re.search(r'-CURRENT$',b,re.I): return 'main'
    m=re.match(r'(?:FreeBSD )?(\d+)(?:\.\d+)?-STABLE$',b)
    if m: return f"stable/{m[1]}"
    return b

REV=r'(\d+(?:\.\d+)+)'
def parse_corrections(s,yy):
    out=[]; branch=''; path=''
    for l in s.split('\n'):
        l=l.rstrip().replace('\t','        '); x=l.strip()
        m=re.match(r'^((?:stable|releng|head|main|current)/?[\w./-]*?)/?\s+(r?\d{5,6}|[0-9a-f]{12,40})\b(?:\s+(\S+-n\d+))?',x)
        if m and not (m[2].isdigit() and len(m[2])>6):
            b=m[1].rstrip('/'); r=m[2]
            if re.fullmatch(r'r?\d{5,6}',r): out.append({'branch':normbranch(b),'hash':'','rev':'r'+r.lstrip('r'),'kind':'svn'})
            else: out.append({'branch':normbranch(b),'hash':r,'rev':m[3] or '','kind':'git'})
            continue
        y=re.match(r'^(RELENG_\w+|HEAD|TRUNK|CURRENT|MAIN)(?:\s+\([^)]*\))?$',x)
        y=y or re.search(r'\(tag: (RELENG_\w+|HEAD)\)$',x)
        if y: branch=normbranch(y[1])
        m=re.match(r'^((?:src|ports|doc)/\S+|[a-z][\w.-]*(?:/[\w.:+-]+)+)$',x)
        if m: path=m[1]; continue
        m=re.match(r'^(RELENG_\w+|HEAD|TRUNK|CURRENT|MAIN)(?:\s+\([^)]*\))?\s+'+REV+'$',x)
        if m and path: out.append({'branch':normbranch(m[1]),'hash':'','rev':m[2],'kind':'cvs','path':cvspath(path)}); continue
        m=re.match(r'^((?:src|ports)/\S+|[a-z][\w.-]*(?:/[\w.:+-]+)+)\s+'+REV+'$',x)
        if m: out.append({'branch':'ports' if m[1].startswith('ports/') else branch,'hash':'','rev':m[2],'kind':'cvs','path':cvspath(m[1])})
    return out
def cvspath(p): return p[4:] if p.startswith('src/') else p
