#!/usr/bin/env python3
"""Download the advisory list, the .asc files and the patches the lock (or --update) needs.

Plain GETs to freebsd.org, at most 6 at a time, with retry and back-off; files already present are kept.
Every present file is compared with rules/freebsd-advisories.lock.json; a difference is reported and fails the run.
  adv_fetch.py             fetch what the lock lists
  adv_fetch.py --update    also read the live advisory list and add advisories the lock does not have
  adv_fetch.py --recheck   download every locked file again and compare, to detect upstream edits (writes nothing)
"""
import os,sys; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from adv_lib import *
import time,bz2,gzip,lzma,urllib.request,urllib.error
from concurrent.futures import ThreadPoolExecutor
LIST='https://www.freebsd.org/security/advisories/'
PURL='https://security.FreeBSD.org/patches/'
MAXPAR=6
def get(u,tries=5):
    """bytes, or None when the server says 404"""
    for i in range(tries):
        try:
            with urllib.request.urlopen(urllib.request.Request(u,headers={'User-Agent':'adv-fetch (advisory corpus builder)'}),timeout=40) as h: return h.read()
        except urllib.error.HTTPError as e:
            if e.code in(404,410): return None
            err=e
        except Exception as e: err=e
        time.sleep(2*2**i)
    raise RuntimeError(f'{u}: {err}')
def unpack(b):
    return bz2.decompress(b) if b[:3]==b'BZh' else gzip.decompress(b) if b[:2]==b'\x1f\x8b' else lzma.decompress(b) if b[:6]==b'\xfd7zXZ\0' else b
def save(p,b):
    t=p+'.adv_tmp'; open(t,'wb').write(b); os.replace(t,p)
def asc_url(i): return LIST+'FreeBSD-'+i+'.asc'
def asc_path(i): return os.path.join(P.advisories,'FreeBSD-'+i+'.asc')
def patch_path(i,u):
    return os.path.join(P.patches,'adv_'+i.split('.')[0]+'__'+re.sub(r'\.(bz2|gz|xz)$','',re.sub(r'[^\w.+-]','_',u.rsplit('/',1)[1])))
def get_patch(i,u):
    """path of the patch on disk (decompressed), or None if upstream has no such file"""
    p=patch_path(i,u)
    if not os.path.exists(p):
        b=get(u)
        if not b or b.lstrip()[:1]==b'<': return None
        save(p,unpack(b))
    return p
def live_ids():
    h=get(LIST).decode('utf-8','replace')
    return sorted(set(re.findall(r'FreeBSD-(SA-\d\d:\d+[\w.+-]*?)\.asc',h)),key=idkey)
def notes():
    """svn revision -> commit map lives in refs/notes/commits; kept in its own repository so --src is untouched"""
    if gtxt('rev-parse','-q','--verify','refs/notes/commits',repo=P.notes).strip(): return
    url=gtxt('config','remote.origin.url').strip(); os.makedirs(P.notes,exist_ok=True); git('init','-q','--bare',repo=P.notes)
    r=git('fetch','-q','--depth','1',url,'refs/notes/commits:refs/notes/commits',repo=P.notes)
    if r.returncode: sys.exit('cannot fetch refs/notes/commits: '+r.stderr.decode()[-300:])
def main():
    a=args(__doc__.split('\n')[0],lambda ap:(ap.add_argument('--update',action='store_true',help='add advisories that are not in the lock'),ap.add_argument('--recheck',action='store_true',help='re-download locked files and compare')))
    os.makedirs(P.advisories,exist_ok=True); os.makedirs(P.patches,exist_ok=True); L=load_lock()['advisories']; bad=[]
    if a.recheck:
        def ck(x):
            u,h=x; b=get(u); return u if b is None or sha(unpack(b) if '/patches/' in u else b)!=h else None
        w=[(v['url'],v['sha256']) for v in L.values()]+[(v['patch']['url'],v['patch']['sha256']) for v in L.values() if v.get('patch')]
        with ThreadPoolExecutor(MAXPAR) as ex: bad=[u for u in ex.map(ck,w) if u]
        print(f'rechecked {len(w)} upstream files, {len(bad)} changed'); [print('CHANGED UPSTREAM',u) for u in bad]; sys.exit(1 if bad else 0)
    ids=list(L)
    if a.update or not L:
        live=live_ids(); new=[i for i in live if i not in L]; gone=[i for i in L if i not in live]; ids+=new
        print(f'live list: {len(live)} advisories, {len(new)} not in the lock'); [print('NO LONGER LISTED',i) for i in gone]; notes()
    def one(i):
        p=asc_path(i); n=0
        if not os.path.exists(p):
            b=get(asc_url(i))
            if b is None: return i,'missing upstream',0
            save(p,b); n=1
        v=L.get(i)
        if v and fsha(p)!=v['sha256']: return i,'differs from lock: '+v['url'],n
        if v and v.get('patch'):
            had=os.path.exists(patch_path(i,v['patch']['url'])); q=get_patch(i,v['patch']['url']); n+=not had
            if not q or fsha(q)!=v['patch']['sha256']: return i,'patch differs from lock: '+v['patch']['url'],n
        return i,'',n
    with ThreadPoolExecutor(MAXPAR) as ex: r=list(ex.map(one,ids))
    bad=[x for x in r if x[1]]; print(f'{len(ids)} advisories present, {sum(x[2] for x in r)} files downloaded, {len(bad)} changed'); [print('CHANGED',x[0],x[1]) for x in bad]
    if bad and not a.allow_changed: sys.exit(1)
if __name__=='__main__': main()
