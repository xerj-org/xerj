#!/usr/bin/env python3
"""Checks of the advisory data. Exit 1 if any fails. --rebuild also builds twice into scratch and compares sha256."""
import os,sys; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from adv_lib import *
import adv_classify as C
bad=[];n=0
def ok(name,cond,got=''):
    global n; n+=1
    if not cond: bad.append(name); print('FAIL',name,str(got)[:300])
def main():
    a=args(__doc__.split('\n')[0],lambda ap:ap.add_argument('--rebuild',action='store_true',help='also prove byte-identical output'))
    A={d['_id']:d for d in map(json.loads,open(os.path.join(P.out,'fbsd-advisory.ndjson'),encoding='utf-8'))}
    V=[json.loads(l) for l in open(os.path.join(P.out,'fbsd-vuln.ndjson'),encoding='utf-8')]; L=load_lock()['advisories']; R=C.load(P.classes)
    by=collections.defaultdict(list); [by[v['advisory']].append(v) for v in V]
    f=lambda i,name:next((v for v in by[i] if v['name']==name),{'code_before':'','code_after':'','added_guards':[],'diff':''})
    # coverage and schema
    ok('one record per .asc',len(A)==len(adv_files())==len(L),(len(A),len(adv_files()),len(L)))
    ok('at least the 760 advisories of 2026-12-21',len(A)>=760,len(A))
    for k in('title','category','module','announced','affects','problem','impact','bug_class','bug_class_why','url'): ok('never blank: '+k,all(d[k] for d in A.values()),[i for i,d in A.items() if not d[k]][:5])
    ok('dates are ISO',all(re.fullmatch(r'\d{4}-\d\d-\d\d',d['announced']) for d in A.values()))
    ok('announced year fits the id',all(abs(int(d['announced'][:4])-d['year'])<=1 for d in A.values()),[i for i,d in A.items() if abs(int(d['announced'][:4])-d['year'])>1])
    ok('classes are in the vocabulary',{d['bug_class'] for d in A.values()}<=set(R['classes']))
    ok('ids unique',len({v['_id'] for v in V})==len(V))
    ok('2009+ base advisories have a correction table',all(d['corrected'] for i,d in A.items() if d['year']>=2009 and i!='SA-19:26.mcu'),[i for i,d in A.items() if d['year']>=2009 and not d['corrected']])
    ok('every kernel advisory has code',all(by[i] for i,d in A.items() if d['in_sys']),[i for i,d in A.items() if d['in_sys'] and not by[i]])
    ok('vuln paths are kernel paths',all(v['path'].startswith('sys/') for v in V))
    ok('modified functions differ',all(v['code_before']!=v['code_after'] for v in V if not v['truncated']))
    ok('full functions end with a brace',all((v['code_before'] or v['code_after']).rstrip()[-1:] in('}',')',';') for v in V if not v['partial'] and not v['truncated']),[v['_id'] for v in V if not v['partial'] and not v['truncated'] and (v['code_before'] or v['code_after']).rstrip()[-1:] not in('}',')',';')][:5])
    ok('no absolute paths',not any(BASE in json.dumps(x) for x in list(A.values())+V))
    # lock
    ok('lock pins 40-character commits',all(re.fullmatch('[0-9a-f]{40}',q['hash']) for e in L.values() for q in e.get('commits',[])))
    ok('lock functions equal the data',all(sorted({v['path']+':'+v['name'] for v in by[i]})==L[i].get('functions',[]) for i in A))
    ok('lock sha256 matches the files',all(fsha(os.path.join(P.advisories,'FreeBSD-'+i+'.asc'))==e['sha256'] for i,e in L.items()))
    # parsers on small inputs
    u=parse_patch('Index: sys/a.c\n--- sys/a.c.orig\n+++ sys/a.c\n@@ -1,3 +1,3 @@\n int\n-x = 1;\n+x = 2;\n y;\n'); ok('unified diff',len(u)==1 and u[0]['raw']=='sys/a.c' and pm_lines(u[0])=={'-x=1;':1,'+x=2;':1},u)
    c=parse_patch('  *** kern/a.c\tx\n  --- kern/a.c\ty\n  ***************\n  *** 1,2 ****\n  ! old(1);\n    keep;\n  --- 1,2 ----\n  ! new(1);\n    keep;\n'); ok('context diff',len(c)==1 and pm_lines(c[0])=={'-old(1);':1,'+new(1);':1},c)
    # eras
    d=A['SA-26:103.ptrace']; vs={v['name'] for v in by['SA-26:103.ptrace']}
    ok('26:103 header',d['cve']==['CVE-2026-127758'] and d['announced']=='2026-12-02' and d['bug_class']=='use-after-free' and len(d['corrected'])==6,d['bug_class'])
    ok('26:103 commit',d['fix_branch']=='stable/15' and d['fix_commits'][0].startswith('913ba4afd290'),d['fix_commits'])
    ok('26:103 functions',{'issignal','ptracestop','ptrace_action','cursig'}<=vs and {'sys/kern/kern_sig.c','sys/kern/sys_process.c'}<=set(d['files']),vs)
    ok('26:103 guard',any('TDB_INREMOTEREQ' in g for v in by['SA-26:103.ptrace'] for g in v['added_guards']))
    ok('26:48 zeroing (git)',any(g.startswith('zeroing') for v in by['SA-26:48.compat32'] for g in v['added_guards']),[v['added_guards'] for v in by['SA-26:48.compat32']])
    ok('24:02 split fix found',any('p_cansee' in v['calls_added'] or any('p_cansee' in g for g in v['added_guards']) for v in by['SA-24:02.tty']))
    v=f('SA-19:15.mqueuefs','sys_kmq_timedreceive') if any(x['name']=='sys_kmq_timedreceive' for x in by['SA-19:15.mqueuefs']) else (by['SA-19:15.mqueuefs'] or [{}])[0]
    ok('19:15 (svn) refcount',A['SA-19:15.mqueuefs']['bug_class']=='refcount' and v.get('path')=='sys/kern/uipc_mqueue.c',v.get('path'))
    v=f('SA-13:05.nfsserver','nfsrvd_readdir'); ok('13:05 (svn) VDIR check','VDIR' in v['code_after'] and 'v_type != VDIR' in ' '.join(v['added_guards']),v['added_guards'])
    v=f('SA-02:37.kqueue','pipe_kqfilter'); ok('02:37 (cvs) NULL check',any(g=='null-check: cpipe == NULL' for g in v['added_guards']) and 'cpipe == NULL' not in v['code_before'],v['added_guards'])
    ok('05:08 (cvs) zeroing',any(g.startswith('zeroing') for v in by['SA-05:08.kmem'] for g in v['added_guards']))
    v=f('SA-98:03.ttcp','tcp_input'); ok('98:03 (inline patch) full function','TF_NOPUSH' in v['diff'] and len(v['code_before'])>10000,(len(v['code_before']),v['diff'][:200]))
    ok('99:04 context diff resolved','sys/kern/imgact_elf.c' in A['SA-99:04.core']['files'],A['SA-99:04.core']['files'])
    ok('batch commit split: 11:04 is not a kernel advisory',not A['SA-11:04.compress']['in_sys'] and A['SA-11:05.unix']['in_sys'])
    ok('ports advisory has no fix',A['SA-00:46.screen']['fix_method']=='ports' and not by['SA-00:46.screen'])
    if a.rebuild:
        import subprocess,tempfile
        with tempfile.TemporaryDirectory(prefix='adv_',dir=P.cache) as t:
            h=[]
            for k,seed in(('a','1'),('b','2')):
                r=subprocess.run([sys.executable,os.path.join(os.path.dirname(os.path.abspath(__file__)),'adv_build.py'),'--no-fetch','--src',P.src,'--advisories',P.advisories,'--patches',P.patches,'--rules',P.rules,'--cache',P.cache,'--out',os.path.join(t,k)],env=dict(os.environ,PYTHONHASHSEED=seed),capture_output=True,text=True)
                h.append([fsha(os.path.join(t,k,x)) for x in('fbsd-advisory.ndjson','fbsd-vuln.ndjson')] if r.returncode==0 else r.stderr[-300:])
            h.append([fsha(os.path.join(P.out,x)) for x in('fbsd-advisory.ndjson','fbsd-vuln.ndjson')]); ok('two rebuilds are byte-identical to the data',h[0]==h[1]==h[2],h); print('sha256',h[0])
    print(f'{n-len(bad)}/{n} checks passed'); sys.exit(1 if bad else 0)
if __name__=='__main__': main()
