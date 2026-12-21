#!/usr/bin/env python3
"""Find the fix of every base-system advisory that the lock does not hold yet, on ONE branch, and pin it in the lock.

Order of evidence (field "method"):
  git            full or short hash printed in the advisory
  svn            r-number, mapped through refs/notes/commits ("svn path=/stable/12/; revision=344706")
  cvs-date       CVS era: branch + file paths + "Corrected" time, matched to the converted commit
  patch-match    no usable revision: the commit whose added/removed lines equal those of the published patch
  patch-on-base  the patch applied to the file version just before the correction date
  patch          hunks only (functions will be partial)
  manual-subject five advisories with no usable reference; found by date and subject
Existing lock entries are never changed unless --reresolve is given."""
import os,sys; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from adv_lib import *
import datetime,calendar
from concurrent.futures import ThreadPoolExecutor
import adv_fetch as F
REFS=set()
def ref(b):
    if not REFS: REFS.update(gtxt('for-each-ref','--format=%(refname)').split())
    r='refs/remotes/origin/'+b; return r if r in REFS else None
def svnmap():
    ls=[l for l in gtxt('ls-tree','-r','refs/notes/commits',repo=P.notes).split('\n') if l]
    ent=[(l.split()[2],l.split('\t')[1].replace('/','')) for l in ls]
    b=git('cat-file','--batch',repo=P.notes,inp='\n'.join(e[0] for e in ent).encode()).stdout; m=collections.defaultdict(list); pos=0
    for _,c in ent:
        nl=b.index(b'\n',pos); n=int(b[pos:nl].split()[2]); x=re.search(rb'svn path=(\S+); revision=(\d+)',b[nl+1:nl+1+n]); pos=nl+n+2
        if x: m[x[2].decode()].append((c,x[1].decode().strip('/')))
    return m
def bkey(b):
    """newest stable first, then main, then newest releng"""
    m=re.match(r'(stable|releng)/(\d+)(?:\.(\d+))?',b)
    return (0 if m[1]=='stable' else 2,-int(m[2]),-int(m[3] or 0)) if m else (1,0,0) if b=='main' else (3,0,0)
# r-numbers issued after the 2020-12 svn->git switch have no note; found by reading releng around the Corrected time.
# SA-01:39: patch files are gone from the server; same correction date, subject "Better TCP initial sequence number randomness".
MANUAL={'SA-01:39.tcp-isn':('stable/4',['7c60d0c16fe3847b1439874b056bbd53132354c7']),
 'SA-21:01.fsdisclosure':('releng/12.2',['6bddcd7682b1ac90f01134c7ffa3f9ed023b1338','fdf069c1689b5d958540b34519e65a4cceb42545']),
 'SA-21:02.xenoom':('releng/12.2',['4e71c6a2e1671b563f36bbcfff5ff9981631dc2b','0b9b9a15c24142efcd675b454843991856af1c97']),
 'SA-21:17.openssl':('releng/12.2',['895e0245469']),'SA-23:05.openssh':('releng/12.4',['e374f1ec937'])}
def full(h): return gtxt('rev-parse','-q','--verify',h+'^{commit}').strip()
def ctime(h): return int(gtxt('log','-1','--no-walk','--format=%ct',h).strip())
def sibling(h,b):
    """the listed commit only bumped UPDATING/newvers.sh: same subject, same branch, under 2 h apart"""
    s=gtxt('log','-1','--no-walk','--format=%s',h).strip(); t=ctime(h)
    return [l[:40] for l in gtxt('log','--format=%H %s',f'--since={t-7200}',f'--until={t+7200}',ref(b)).split('\n') if l[41:]==s and l[:40]!=h]
def by_rows(r,sm):
    if r['_id'] in MANUAL:
        b,hs=MANUAL[r['_id']]; hs=[full(h) for h in hs]
        if all(hs): return dict(method='manual-subject',branch=b,commits=[{'hash':h} for h in hs])
    g=collections.defaultdict(list); big=[]; note=[]
    for c in r['corrected']:
        if c['kind'] in('git','svn') and c['branch']: g[c['branch']].append(c)
    for b in sorted(g,key=bkey):
        cs=[]
        for c in g[b]:
            if c['kind']=='git': h=full(c['hash'])
            else:
                want='head' if b=='main' else b
                h=next((h for h,p in sm.get(c['rev'][1:],[]) if (p==want or p.startswith(want+'/')) and full(h)),'')
            if h: cs.append(h)
            else: note.append(f"{b} {c['hash'] or c['rev']}: not in clone")
        cs=list(dict.fromkeys(cs)); use=[h for h in cs if useful(changed(h))]
        if cs and not use and ref(b): use=[s for h in cs for s in sibling(h,b) if useful(changed(s))]
        n=sum(len(useful(changed(h))) for h in use)
        if use and all(c[1].startswith('tests/') for h in use for c in useful(changed(h))):
            note.append(f'{b}: the listed commit only adds tests'); use=[]
        if use:
            x=dict(method=g[b][0]['kind'],branch=b,commits=[{'hash':h} for h in use])
            if note: x['note']=note
            if n<=40: return x
            big.append((n,len(big),x))              # vendor import: look for a branch with the bare fix
    if big: return min(big)[2]
    return dict(method='',branch='',commits=[],note=note)
def ts(d):
    for f in('%Y-%m-%d %H:%M:%S','%Y-%m-%d %H:%M','%Y-%m-%d'):
        try: return calendar.timegm(datetime.datetime.strptime(d,f).timetuple())
        except ValueError: pass
ANCH={}
def upto(b,z):
    """tip of branch b at the end of the year after z: saves walking 25 years of history on every query"""
    y=datetime.datetime.fromtimestamp(z,datetime.timezone.utc).year+1; k=(b,y)
    if y>2024: return ref(b)
    if k not in ANCH: ANCH[k]=gtxt('rev-list','-1',f'--until={calendar.timegm((y,12,31,0,0,0))}',ref(b)).strip() or ref(b)
    return ANCH[k]
def log(b,a,z,paths):
    return [(l[:40],int(l[41:])) for l in gtxt('log','--format=%H %ct',f'--since={int(a)}',f'--until={int(z)}',upto(b,z),'--',*paths).split('\n') if l]
def by_cvs(r):
    g=collections.defaultdict(list)
    for c in r['corrected']:
        if c['kind']=='cvs' and c['branch'] and not NOISE.search(c['path']) and not c['path'].startswith('ports/'): g[c['branch']].append(c['path'])
    for b in sorted(g,key=bkey):
        if not ref(b): continue
        paths=list(dict.fromkeys(g[b])); ds=[ts(d['date']) for d in r['corrected_dates'] if d['branch']==b and d['date']]
        ds=ds or [ts(d['date']) for d in r['corrected_dates'] if d['date']] or [ts(r['announced'])]; best={}
        for h,t in log(b,min(ds)-3*86400,max(ds)+3*86400,paths[:400]):
            for c in changed(h):
                if c[1] in paths:
                    d=min(abs(t-x) for x in ds)
                    if c[1] not in best or d<best[c[1]][0]: best[c[1]]=(d,h)
        if best:
            by=collections.defaultdict(list)
            for p in sorted(best): by[best[p][1]].append(p)
            return dict(method='cvs-date',branch=b,commits=[{'hash':h,'paths':v} for h,v in sorted(by.items(),key=lambda x:(ctime(x[0]),x[0]))],
                        note=[f'{b}: {p} is listed but no commit within 3 days changes it' for p in paths if p not in best][:5])
    return dict(method='',branch='',commits=[],note=[])

def pick(r,branch):
    """patch URLs of an advisory, the one for the resolved branch first"""
    us=[]
    for u in r['patch_urls']:
        u=F.PURL+re.search(r'/patches/(.+)$',u)[1]; n=u.rsplit('/',1)[1]
        if u not in us and re.search(r'patch|diff',n) and not re.search(r'\.t[gb]z|\.tar',n): us.append(u)
    m=re.search(r'/(\d+)',branch or ''); mj=m[1] if m else ''
    def key(u):
        n=re.sub(r'\.(patch|diff).*','',u.rsplit('/',1)[1]); nums=re.findall(r'(?<![\d.])(\d{1,2})(?:[._-]?(?:\d+|x|stable))?(?!\d)',n)
        if mj and int(mj)<10: nums+=[x[0] for x in re.findall(r'(?<!\d)(\d)(\d{1,2})(?!\d)',n)]
        return 0 if mj in nums else 1 if not nums else 2
    return sorted(us,key=key)
TREE={}
def tree(b):
    if b not in TREE: TREE[b]=gtxt('ls-tree','-r','--name-only',ref(b)).split('\n')
    return TREE[b]
OLD=['stable/4','stable/3','stable/2.2','stable/2.1']
def repo_path(raw,text):
    """map a path written in a patch to a repository path"""
    p=re.sub(r'/Attic/','/',raw); p=re.sub(r'^.*?/?(?:CVS/src|FreeBSD-CVS/src|freebsd/src|ncvs/src|usr/src)/','',p).lstrip('/'); p=re.sub(r'^(?:\./|src/)','',p)
    for b in ['main']+OLD+['stable/5','stable/6','stable/7','stable/8']:
        if not ref(b): continue
        s=set(tree(b))
        if p in s: return p
    hints=[h.strip('/') for h in re.findall(r'cd /usr/src/(\S+)',text)]
    for q in [h+'/'+p for h in hints]+['sys/'+p]:
        if any(q in tree(b) for b in OLD+['main'] if ref(b)): return q
    for b in OLD:
        c=[x for x in tree(b) if x.endswith('/'+p)] if ref(b) else []
        if len(c)==1: return c[0]
    return p
def patch_files(r,e):
    if e.get('patch'):
        with open(F.patch_path(r['_id'],e['patch']['url']),encoding='utf-8',errors='replace') as f: t=f.read()
    elif r['_inline']: t=r['_text']
    else: return []
    out=[]
    for x in parse_patch(t):
        if x['raw'].endswith(('UPDATING','newvers.sh')): continue
        x['path']=repo_path(x['raw'],r['_text']); out.append(x)
    return out
def commit_lines(h,path):
    c=collections.Counter()
    for l in gtxt('diff-tree','-p','-U0','--no-renames',h+'^',h,'--',path).split('\n'):
        if l[:1] in '+-' and l[:3] not in('+++','---') and l: c[l[0]+norm_ws(l[1:])]+=1
    for k in('+','-'): c.pop(k,None)
    return c
def candidates(r,files,branches,lo,hi):
    return {(f,b):log(b,lo,hi,[f]) for f in files for b in branches if ref(b)}
def window(r,b=None,d=0):
    ds=[ts(x['date']) for x in r['corrected_dates'] if x['date'] and (not b or x['branch']==b)]
    a=ts(r['announced'])
    if b: return (min(ds or [a])-d*86400,max(ds or [a])+d*86400)
    return ((min(ds)-45*86400) if ds else a-240*86400,max(ds+[a])+45*86400)

def resolve(ids,L):
    """returns {id: lock entry} for ids"""
    R={r['_id']:r for r in map(parse_text,adv_files())}; todo=[R[i] for i in ids]
    out={i:{'url':F.asc_url(i),'sha256':fsha(F.asc_path(i))} for i in ids}
    base=[r for r in todo if r['category']!='ports']; sm=svnmap(); [ref('main')]
    def one(r):
        x=by_rows(r,sm)
        if not x['commits']:
            y=by_cvs(r); y['note']=x.get('note',[])+y['note']; x=y
        return r['_id'],x
    with ThreadPoolExecutor(6) as ex: res=dict(ex.map(one,base))
    # patches: every kernel advisory (to cross-check the commit) and everything still unresolved
    def paths(i): return [c[1] for q in res[i]['commits'] for c in useful(changed(q['hash'])) if 'paths' not in q or c[1] in q['paths']]
    def pat(r):
        i=r['_id']; fs=paths(i)
        if fs and not any(p.startswith('sys/') for p in fs): return
        for u in pick(r,res[i]['branch']):
            p=F.get_patch(i,u)
            if p: res[i]['patch']={'url':u,'sha256':fsha(p)}; return
        if r['patch_urls'] : res[i].setdefault('note',[]).append('no published patch file could be downloaded')
    with ThreadPoolExecutor(F.MAXPAR) as ex: list(ex.map(pat,base))
    for b in ['main']+OLD+['stable/5','stable/6','stable/7','stable/8']: tree(b) if ref(b) else 0
    PF={r['_id']:patch_files(r,res[r['_id']]) for r in base}
    # a commit can fix several advisories (all of the 2009-2016 batches did): keep only this advisory's files
    who=collections.defaultdict(set)
    for k,v in list(res.items())+[(k,v) for k,v in L.items() if k not in res]:
        for q in v.get('commits',[]): who[q['hash']].add(k)
    for r in base:
        i=r['_id']; pp={x['path'] for x in PF[i]}
        for q in res[i]['commits']:
            cur=[c[1] for c in useful(changed(q['hash'])) if 'paths' not in q or c[1] in q['paths']]; keep=cur
            if pp and not any(p.startswith('sys/') for p in pp): keep=[p for p in cur if not p.startswith('sys/')]
            if len(who[q['hash']])>1:
                if pp: keep=[p for p in keep if p in pp]
                else:
                    other={x['path'] for k in who[q['hash']]-{i} for x in PF.get(k,[])}; keep=[p for p in keep if p not in other]
            if not keep: res[i].setdefault('note',[]).append(f"{q['hash'][:12]} has no file of the published patch"); keep=cur if pp and any(p.startswith('sys/') for p in pp) else [p for p in cur if not p.startswith('sys/')]
            if len(keep)<len(cur): q['paths']=sorted(keep)
        res[i]['commits']=[q for q in res[i]['commits'] if q.get('paths') is None or q['paths']]
    # files the patch changes but the resolved commit does not, and advisories with no commit at all
    fetch_blobs([o for r in base if PF[r['_id']] for q in res[r['_id']]['commits'] for c in changed(q['hash']) if c[1] in {x['path'] for x in PF[r['_id']]} for o in c[2:]])
    def thin(r):
        """kernel files the commit does touch, but with under 60% of the patch's changed lines: the fix was split"""
        i=r['_id']; have=set(paths(i)); out=set()
        for f in sorted({x['path'] for x in PF[i] if x['path'] in have and x['path'].startswith('sys/')}):
            cl=sum((commit_lines(q['hash'],f) for q in res[i]['commits']),collections.Counter()); best=0
            for x in PF[i]:
                pl=pm_lines(x)
                if x['path']==f and pl: best=max(best,sum((pl&cl).values())/sum(pl.values()))
            if best<0.6: out.add(f)
        return out
    with ThreadPoolExecutor(6) as ex: TH=dict(zip([r['_id'] for r in base],ex.map(thin,base)))
    jobs=[]
    for r in base:
        i=r['_id']; have=set(paths(i))-TH[i]; miss=[x for x in PF[i] if x['path'] not in have and x['path'].startswith('sys/')]
        if not miss: continue
        if res[i]['commits']: br=[res[i]['branch']]; w=window(r,br[0],90)
        else: br=['main']+OLD if r['year']<2002 else [d['branch'] for d in r['corrected_dates'] if d['branch']]; w=window(r)
        jobs.append((r,miss,candidates(r,sorted({x['path'] for x in miss}),list(dict.fromkeys(br)),*w)))
    need=[]
    for r,miss,cand in jobs:
        for (f,b),hs in cand.items():
            for h,_ in hs: need+=[o for c in changed(h) if c[1]==f for o in c[2:]]
            if r['year']<2002 and not res[r['_id']]['commits']:
                bh=gtxt('rev-list','-1',f'--until={window(r)[1]}',upto(b,window(r)[1])).strip(); need+=re.findall(r'\b[0-9a-f]{40}\b',gtxt('ls-tree',bh,f)) if bh else []
    fetch_blobs(need)
    def match(j):
        r,miss,cand=j; i=r['_id']; got=[]
        for f in sorted({x['path'] for x in miss}):
            best=None; part={}
            for (g,b),hs in cand.items():
                if g!=f: continue
                for h,t in hs:
                    if any(h==q['hash'] for q in res[i]['commits']): continue
                    cl=commit_lines(h,f)
                    for k,x in enumerate(y for y in miss if y['path']==f):
                        pl=pm_lines(x); n=sum(pl.values())
                        s=sum((pl&cl).values())/n if n else 0; m=sum(cl.values())
                        if m>=3 and sum((pl&cl).values())/m>=0.8: part[h]=b      # commit wholly inside the patch: one part of a split fix
                        key=(round(s,3),-(['main']+OLD).index(b) if b in ['main']+OLD else -9,-abs(t-window(r)[1]),h)
                        if s>=0.6 and (best is None or key>best[0]): best=(key,h,b)
            got.append((f,[(best[1],best[2])] if best else sorted(part.items())))
        return i,got
    with ThreadPoolExecutor(6) as ex: M=list(ex.map(match,jobs))
    for (i,got),(r,miss,cand) in zip(M,jobs):
        x=res[i]; by=collections.defaultdict(list); rest=[]
        for f,bs in got:
            for h,b in bs: by[(b,h)].append(f)
            if not bs: rest.append(f)
        if by:
            if not x['commits']: x['method']='patch-match'; x['branch']=','.join(sorted({k[0] for k in by},key=bkey))
            for (b,h),fs in sorted(by.items(),key=lambda z:(ctime(z[0][1]),z[0])): x['commits'].append({'hash':h,'paths':sorted(fs),'via':'patch-match'})
        if rest and x['commits']: x.setdefault('note',[]).append('patch also has changes that no nearby commit on the branch has, in: '+', '.join(rest[:6]))
        if rest and r['year']<2002: x['base']=[z for z in (on_base(r,[y for y in miss if y['path']==f],cand,f) for f in rest) if z]
        if not x['commits']: x['method']='patch-on-base' if x.get('base') else 'patch'
    for r in base:
        i=r['_id']; x=res[i]
        if not x['commits'] and not x['method'] and PF[i]: x['method']='patch'; x['branch']=''
        if x['method']=='patch' and not x.get('patch'): x['inline']=True
        if x['method']=='patch-on-base' and not x.get('patch'): x['inline']=True
        out[i].update({k:x[k] for k in('method','branch','commits','base','patch','inline','note') if x.get(k)})
        if not x['method']: out[i]['method']='none'
    for r in todo:
        if r['category']=='ports': out[r['_id']]['method']='ports'
    return out
def apply(text,hunks):
    """apply hunks by content (whitespace-insensitive, nearest to the stated line); None if any hunk does not fit"""
    L=text.split('\n'); N=[norm_ws(x) for x in L]; off=0
    for h in hunks:
        old=h['old']; new=h['new']
        while old and new and old[-1].strip()=='' and new[-1].strip()=='': old=old[:-1]; new=new[:-1]
        o=[norm_ws(x) for x in old]; k=len(o)
        if not k: return None
        pos=[a for a in range(len(N)-k+1) if N[a]==o[0] and N[a:a+k]==o]
        if not pos: return None
        a=min(pos,key=lambda z:(abs(z+1-(h['start'] or 1)-off),z)); off+=len(new)-k
        L[a:a+k]=new; N[a:a+k]=[norm_ws(x) for x in new]
    return '\n'.join(L)
def on_base(r,xs,cand,f):
    """{'path','commit','file'}: a version of f, not newer than the fix window, that the patch applies to"""
    for b in ['main']+OLD:
        if not ref(b): continue
        hs=[h for h,_ in cand.get((f,b),[])]; tip=gtxt('rev-list','-1',f'--until={window(r)[1]}',upto(b,window(r)[1])).strip()
        vs=([tip] if tip else [])+[h+'^' for h in hs]
        for c in vs:
            o=re.findall(r'\b[0-9a-f]{40}\b',gtxt('ls-tree',c,f)); t=blobs(o).get(o[0]) if o else None
            if t is None: continue
            for x in xs:
                if apply(t,x['hunks']) is not None: return {'path':f,'commit':full(c),'branch':b}
def main():
    a=args(__doc__.split('\n')[0],lambda ap:(ap.add_argument('--update',action='store_true',help='resolve advisories missing from the lock'),ap.add_argument('--reresolve',action='store_true',help='resolve everything again')))
    l=load_lock(); L=l['advisories']; ids=[os.path.basename(p)[8:-4] for p in adv_files()]
    if a.reresolve: L.clear()
    new=[i for i in ids if i not in L]
    if new and not(a.update or a.reresolve or len(new)==len(ids)): sys.exit(f'{len(new)} advisories are not in the lock ({new[:3]} ...); run with --update')
    if new: L.update(resolve(new,L)); write_lock(l)
    c=collections.Counter(v['method'] for v in L.values()); print(f'lock: {len(L)} advisories, {len(new)} added;',dict(sorted(c.items())))
if __name__=='__main__': main()
