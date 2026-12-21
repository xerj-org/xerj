#!/usr/bin/env python3
"""data/fbsd-advisory.ndjson: one record per advisory. --fill prints the fill rate of every field per era."""
import os,sys; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__)))
from adv_lib import *
ERAS=[('1996-2001 text',1996,2001),('2002-2008 CVS',2002,2008),('2009-2020 SVN',2009,2020),('2021-2026 git',2021,2100)]
def fill(A):
    ks=list(A[0]); print(f"{'field':18}"+''.join(f'{e[0]:>18}' for e in ERAS)+f"{'all':>12}")
    for k in ks:
        def n(rs): return sum(1 for r in rs if r[k] not in('',[],{},None))
        cs=[[r for r in A if a<=r['year']<=b] for _,a,b in ERAS]; print(f'{k:18}'+''.join(f'{n(c):>12}/{len(c):<5}' for c in cs)+f'{n(A):>8}/{len(A)}')
def main():
    a=args(__doc__,lambda ap:ap.add_argument('--fill',action='store_true',help='only report fill rates of the existing file'))
    if not a.fill: import adv_build; adv_build.build(a,('advisory',))
    fill([json.loads(l) for l in open(os.path.join(P.out,'fbsd-advisory.ndjson'),encoding='utf-8')])
if __name__=='__main__': main()
