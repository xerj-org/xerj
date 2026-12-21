#!/usr/bin/env python3
"""One command: fetch what the lock lists, verify it, and write data/fbsd-advisory.ndjson and data/fbsd-vuln.ndjson.

  python3 tools/adv_build.py                      same inputs -> byte-identical output
  python3 tools/adv_build.py --update             also add advisories published since the lock was written
Needs git, a clone (git clone --filter=blob:none --no-checkout https://github.com/freebsd/freebsd-src.git) and
tree_sitter + tree_sitter_c for castlib.py. The byte-identity holds for one version of castlib and tree-sitter."""
import os,sys; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from adv_lib import *
import adv_classify as C
FILES_CAP=400
def check_inputs(allow):
    """every .asc and patch must be the file the lock names"""
    import adv_fetch as F
    L=load_lock()['advisories']; bad=[]
    if not L: sys.exit('no lock file: run adv_fetch.py --update and adv_resolve.py --update')
    have={os.path.basename(p)[8:-4] for p in adv_files()}
    for i in sorted(set(L)-have,key=idkey): bad.append((i,'missing .asc: run adv_fetch.py',True))
    for i in sorted(have-set(L),key=idkey): bad.append((i,'not in the lock: add it with --update',True))
    for i in sorted(have&set(L),key=idkey):
        if fsha(F.asc_path(i))!=L[i]['sha256']: bad.append((i,'the .asc changed since the lock was written: '+L[i]['url'],False))
        q=L[i].get('patch')
        if q:
            p=F.patch_path(i,q['url'])
            if not os.path.exists(p): bad.append((i,'missing patch: run adv_fetch.py',True))
            elif fsha(p)!=q['sha256']: bad.append((i,'the patch changed since the lock was written: '+q['url'],False))
    for i,m,_ in bad: print('INPUT',i,m)
    if any(f for *_,f in bad) or (bad and not allow): sys.exit(f'{len(bad)} inputs do not match the lock')
def build(a,what=('advisory','vuln'),write_functions=False):
    import adv_vuln as V
    check_inputs(a.allow_changed); l=load_lock(); L=l['advisories']; rules=C.load(P.classes)
    adv=[parse_text(p) for p in adv_files()]; recs,files=V.analyze(adv,L); A=[];VU=[]; diff=0
    for r in adv:
        i=r['_id']; e=L[i]; rs=recs.get(i,[]); g=collections.Counter(k for x in rs for k in x['guard_kinds'])
        cls,why,sc=C.classify(r,g,rules); fs=files[i]; names=sorted({x['path']+':'+x['name'] for x in rs})
        if write_functions: e['functions']=names
        elif e.get('functions',[])!=names: diff+=1; print(f"DIFFERS {i}: lock lists {len(e.get('functions',[]))} functions, this build found {len(names)}")
        insys=any(p.startswith('sys/') for p in fs); full=sum(1 for x in rs if not x['partial'])
        cor=[{k:v for k,v in c.items() if v and k!='kind'} for c in r['corrected']]
        A.append(dict(_id=i,title=r['title'],category=r['category'],module=r['module'],announced=r['announced'],year=r['year'],credits=r['credits'],cve=r['cve'],
            affects=r['affects'],background=r['background'],problem=r['problem'],impact=r['impact'],bug_class=cls,bug_class_why=why,bug_class_scores=sc,
            corrected=[dict(branch=c.get('branch',''),hash=c.get('hash',''),**({'revision':c['rev']} if c.get('rev') else {}),**({'path':c['path']} if c.get('path') else {})) for c in cor],
            corrected_dates=[{k:v for k,v in d.items() if v} for d in r['corrected_dates']],patch_urls=r['patch_urls'],
            fix_method=e['method'],fix_branch=e.get('branch',''),fix_commits=[q['hash'] for q in e.get('commits',[])],fix_notes=e.get('note',[]),
            files=fs[:FILES_CAP],files_total=len(fs),functions=sorted({x['name'] for x in rs if x['name'][0]!='('}),in_sys=insys,
            fix_code='full' if full else 'partial' if rs else 'none',url=e['url']))
        for x in rs: VU.append(dict(_id=x['_id'],advisory=i,title=r['title'],announced=r['announced'],bug_class=cls,**{k:v for k,v in x.items() if k!='_id'}))
    if write_functions: write_lock(l)
    if 'advisory' in what: write_ndjson('fbsd-advisory.ndjson',A)
    if 'vuln' in what: write_ndjson('fbsd-vuln.ndjson',VU)
    if diff and not write_functions: print(f'{diff} advisories gave other functions than the lock (castlib changed?); run adv_build.py --relock to accept')
    return A,VU
def main():
    import subprocess
    a=args(__doc__.split('\n')[0],lambda ap:(ap.add_argument('--update',action='store_true',help='add new advisories to the lock'),ap.add_argument('--no-fetch',action='store_true',help='use only files already on disk'),ap.add_argument('--relock',action='store_true',help='accept a changed function list into the lock')))
    fwd=['--src',P.src,'--advisories',P.advisories,'--patches',P.patches,'--rules',P.rules,'--out',P.out,'--cache',P.cache]+(['--allow-changed'] if a.allow_changed else [])
    here=os.path.dirname(os.path.abspath(__file__)); fresh=not load_lock()['advisories']; up=['--update'] if a.update else []
    if not a.no_fetch and subprocess.run([sys.executable,here+'/adv_fetch.py']+fwd+up).returncode: sys.exit('fetch failed')
    if (a.update or fresh) and subprocess.run([sys.executable,here+'/adv_resolve.py']+fwd+up).returncode: sys.exit('resolve failed')
    build(a,write_functions=a.update or fresh or a.relock)
if __name__=='__main__': main()
