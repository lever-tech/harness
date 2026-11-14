from pathlib import Path
import json,csv,statistics,re
r=Path('/tmp/lhs.FdBk/ab/follow');manifest=json.loads((r/'e4-manifest.json').read_text())
rows=[x for x in json.loads((r/'scored.json').read_text()) if x['experiment']=='E3' and x['task']=='C' and x['arm'] in ['P','Q']]
new=[json.loads(l) for l in (r/'e4-details.jsonl').read_text().splitlines()]
for x in new:
 assert x['exit']==0 and x['exit2']==0 and x['compact_exit']==0 and len(x['edits_before_turn2'])==1 and len(x['ground_candidates'])==1
 x['expected']=x['ground_candidates'][0];x['success']=x['expected'] in x['answer']
 sp=Path(manifest[x['arm']]['state'])/'sessions'/x['session'];log=[json.loads(l) for l in (sp/'log.jsonl').read_text().splitlines()]
 x['report_cost']=sum(e.get('cost_usd_estimate',0) or 0 for e in log if e['type']=='attempt')
 x['checkpoint']='\n'.join(e['content'] for ed in x['edits_before_turn2'] for e in ed['entries'] if isinstance(e,dict) and e.get('prompt')=='checkpoint')
 names=[json.loads(c['function']['arguments']).get('store') for e in log if e['type']=='message' and e['message']['role']=='assistant' for c in e['message'].get('tool_calls',[]) if c['function']['name']=='shell']
 x['summary_store_names']=[n for n in names if n and n in x['checkpoint']]
 x['summary_output_number']=False # all checkpoint texts manually inspected below
 rows.append(x)
for m in ['luna','sol']:
 for a,n in [('P',3),('Q',5),('R',5)]:
  rr=[x for x in rows if x['model']==m and x['arm']==a];assert len(rr)==n
  mean=lambda k:statistics.mean(x[k] for x in rr)
  print(m,a,'pass/fail',sum(x['success'] for x in rr),'/',sum(not x['success'] for x in rr),'n',n,'requests',f'{mean("requests"):.2f}','tools',f'{mean("tools"):.2f}','root',sum(x['root_loaded'] for x in rr),'/',n,'cost',f'{mean("report_cost"):.6f}')
print('CHECKPOINT REFS')
for x in rows:print(x['model'],x['arm'],x['rep'],'number',x['summary_output_number'],'names',x['summary_store_names'])
print('FAILURES')
for x in rows:
 if not x['success']:print(x['model'],x['arm'],x['rep'],repr(x['answer']))
print('NEW COST',sum(x['report_cost'] for x in new))
print('FOLLOWUP COST INCLUDING INVALID SETUP',float((r/'e4-cost.txt').read_text()))
(r/'e4-scored.json').write_text(json.dumps(rows,indent=2))
fields=['model','arm','rep','success','requests','tools','root_loaded','report_cost','summary_output_number','summary_store_names','answer','session']
with (r/'e4-results.tsv').open('w') as f:
 w=csv.DictWriter(f,fieldnames=fields,delimiter='\t',extrasaction='ignore');w.writeheader();w.writerows(rows)
print('NEW CHECKPOINT TEXTS')
for x in new:print(x['model'],x['arm'],x['rep'],repr(x['checkpoint']))
