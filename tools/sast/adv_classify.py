"""bug_class from the rules in rules/freebsd-bug-classes.json; no keyword lives in this file."""
import re,json,collections
def load(path):
    R=json.load(open(path,encoding='utf-8'))
    for r in R['rules']:
        r['re']=re.compile(r['pattern'],re.I)
        if r['class'] not in R['classes']: raise SystemExit('unknown class in rules: '+r['class'])
    return R
def classify(adv,guards,R):
    """-> (class, why, scores). guards: Counter of guard kinds the fix added"""
    if adv['_id'] in R.get('overrides',{}): o=R['overrides'][adv['_id']]; return o['class'],'override: '+o['why'],{}
    s=collections.Counter(); hits=collections.defaultdict(list)
    for r in R['rules']:
        for f in r['fields']:
            m=r['re'].search(re.sub(r'\s+',' ',adv.get(f,'')))
            if m: w=r['weight']*R['field_weight'][f]; s[r['class']]+=w; hits[r['class']].append((w,f,m[0][:90]))
    for g in R['guard_rules']:
        if guards.get(g['guard']): s[g['class']]+=g['weight']; hits[g['class']].append((g['weight'],'fix','added '+g['guard']))
    if not s: return 'other','no rule matched',{}
    order=R['tie_break']; best=min(s,key=lambda c:(-round(s[c],3),order.index(c)))
    if s[best]<R['minimum_score']: return 'other',f'best score {s[best]:g} for {best} is below the minimum',{}
    why='; '.join(f'{f}: "{t}"' for w,f,t in sorted(hits[best],key=lambda x:(-x[0],x[1],x[2]))[:4])
    return best,why,{k:round(v,1) for k,v in sorted(s.items(),key=lambda x:(-x[1],x[0]))[:4]}
