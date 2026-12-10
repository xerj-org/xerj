import json,glob,statistics,os,ast,sys
B='/home/make/ai/xerj/benchmarks/rc106-agent-vs-grep-2026-12/'
Qs={}
for p in ['questions.jsonl','corp/questions_corp.jsonl']:
    for l in open(B+p):
        d=json.loads(l); Qs[d.get('id') or d.get('qid')]=d
def lst(v):
    if isinstance(v,list): return v
    try: return ast.literal_eval(v) if v else []
    except Exception: return [v]
def load(f):
    res=None; calls=0
    for l in open(f,errors='replace'):
        try: e=json.loads(l)
        except: continue
        if e.get('type')=='result': res=e
        elif e.get('type')=='assistant': calls+=sum(1 for c in e['message'].get('content',[]) if c.get('type')=='tool_use')
    if not res: return None
    u=res['usage']; b=u.get('input_tokens',0)+u.get('cache_read_input_tokens',0)+u.get('cache_creation_input_tokens',0)
    return dict(turns=res['num_turns'],billed=b,out=u.get('output_tokens',0),cost=res.get('total_cost_usd') or 0,calls=calls,answer=res.get('result') or '')
def ok(q,a):
    d=Qs[q]; a=a.lower()
    return all(str(m).lower() in a for m in lst(d.get('must_match'))) and not any(str(m).lower() in a for m in lst(d.get('must_not_match')))
spend=0
for suite in ['qa','corp_qa']:
  for agent in ['claude-sonnet','claude-haiku','claude-opus']:
    rows={}
    for label,d,arm in [('grep','runs','grep'),('prefetch-nodeepen','runs-fable-nodeepen','grep-fable-prefetch'),('prefetch','runs-fable','grep-fable-prefetch')]:
        pre='' if agent=='claude-opus' else agent+'__'  # opus runs carry no agent prefix
        for f in glob.glob(f'{B}{d}/{suite}/{pre}{arm}__*__r1.jsonl')+(glob.glob(f'{B}{d}/{arm}__q*__r1.jsonl') if agent=='claude-opus' and suite=='qa' else []):  # opus qa runs sit at the runs root
            r=load(f)
            if r: rows.setdefault(os.path.basename(f).split('__')[-2],{})[label]=r
    for label in ['grep','prefetch-nodeepen','prefetch']:
        qs=[q for q in rows if label in rows[q] and 'grep' in rows[q]]
        if not qs: continue
        R=[rows[q][label] for q in qs]
        if label!='grep': spend+=sum(r['cost'] for r in R)
        fails=[q for q in qs if not ok(q,rows[q][label]['answer'])]
        print(f"{suite:8s} {agent:14s} {label:18s} n={len(R)} turns {statistics.mean(r['turns'] for r in R):.1f} calls {statistics.mean(r['calls'] for r in R):.1f} billed {sum(r['billed'] for r in R):,} out {sum(r['out'] for r in R):,} cost ${sum(r['cost'] for r in R):.3f} auto {len(qs)-len(fails)}/{len(qs)} fails {[f[:3] for f in fails]}")
print('spend on prefetch arms $%.2f'%spend)
