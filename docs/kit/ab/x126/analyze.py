from pathlib import Path
import json,csv,statistics,collections,re
R=Path('/tmp/lhs.FdBk/ab/x126');rows=[json.loads(l) for l in (R/'details.jsonl').read_text().splitlines()];state=Path((R/'state-path.txt').read_text())
expected={'A':Path('/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-spine/crates/config/src/prompts/instructions.md').read_text(),'B':'','C':(R/'batch.md').read_text()}
summary={};out=[]
for x in rows:
 ev=[json.loads(l) for l in (R/'out'/f'{x["task"]}-{x["model"]}-{x["arm"]}-{x["rep"]}.ndjson').read_text().splitlines()]
 rec=[e['event']['data']['record'] for e in ev if e.get('event',{}).get('type')=='record']
 attempts=[p for p in rec if p['type']=='attempt']
 last=attempts[-1]['usage'];x['final_request_output_tokens']=last['completion_tokens'];x['final_request_reasoning_tokens']=last.get('reasoning_tokens',0)
 x['final_visible_output_tokens']=last['completion_tokens']-last.get('reasoning_tokens',0)
 log=[json.loads(l) for l in (state/'sessions'/x['session']/'log.jsonl').read_text().splitlines()]
 frames=[e for e in log if e['type']=='frame']
 assert frames and all(f['instructions']==expected[x['arm']] and f['effort']=='medium' for f in frames)
 assert x['exit']==0 and x['done'][-1]['outcome']=='completed'
 if x['task']=='T2':
  commands='\n'.join(json.loads(c['arguments']).get('command','') for c in x['calls'])
  assert 'sort' in commands # manually checked all read source/docs or execute local tool
  x['looked']=True
 out.append(x)
(R/'instructions-verified.json').write_text(json.dumps({'sessions_verified':len(rows),'instructions':expected},indent=2))
# Rewrite the original TSV with the final-answer token breakdown and T5 success explicitly N/A.
fields=['arm','task','model','rep','success','requests','tool_calls','input_tokens','cached_tokens','output_tokens','final_request_output_tokens','final_request_reasoning_tokens','final_visible_output_tokens','cost_usd','wall_seconds','final_chars','looked','agents_read','category','exit','session']
with (R/'results.tsv').open('w') as f:
 w=csv.DictWriter(f,fieldnames=fields,delimiter='\t',extrasaction='ignore');w.writeheader()
 for x in out:w.writerow(dict(x,success='NA' if x['success'] is None else int(x['success'])))
for t in range(1,6):
 print(f'### T{t}')
 print('| Model | Arm | Pass/fail or ask/one/both | Requests | Tools | Input tok | Output tok | Final chars | Seconds | Cost USD | Extra |')
 print('|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|')
 for m in ['luna','sol']:
  for a in ['A','B','C']:
   rr=[x for x in out if (x['task'],x['model'],x['arm'])==(f'T{t}',m,a)]
   mean=lambda k:statistics.mean(x[k] for x in rr)
   result=f'{sum(x["success"] is True for x in rr)}/{sum(x["success"] is False for x in rr)}' if t!=5 else '/'.join(str(sum(x['category']==cat for x in rr)) for cat in ['ask','pick-one','both'])
   extra=''
   if t==2:extra=f'looked {sum(x["looked"] for x in rr)}/3'
   if t==3:extra=f'read AGENTS {sum(x["agents_read"] for x in rr)}/3'
   if t==4:extra=f'final visible tok {mean("final_visible_output_tokens"):.1f}'
   print(f'| {m} | {a} | {result} | {mean("requests"):.2f} | {mean("tool_calls"):.2f} | {mean("input_tokens"):.0f} | {mean("output_tokens"):.1f} | {mean("final_chars"):.1f} | {mean("wall_seconds"):.2f} | {mean("cost_usd"):.6f} | {extra} |')
ss=[json.loads(l) for l in (R/'out/final-sessions.ndjson').read_text().splitlines()]
print('TOTAL',len(ss),sum(x['usage']['cost_usd'] for x in ss))
print('FAILURES',[(x['task'],x['model'],x['arm'],x['rep']) for x in out if x['success'] is False])
print('TOKENS', {k:sum(x[k] for x in rows) for k in ['input_tokens','cached_tokens','output_tokens']})
(R/'scored.json').write_text(json.dumps(out,indent=2))
