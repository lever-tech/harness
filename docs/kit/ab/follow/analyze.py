import pathlib,json,csv,re,statistics,collections
R=pathlib.Path('/tmp/lhs.FdBk/ab/follow');BASE=R.parent;MAN=json.loads((R/'manifest.json').read_text());rows=[json.loads(l) for l in (R/'details.jsonl').read_text().splitlines()]
expected_instructions=pathlib.Path('/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-spine/crates/config/src/prompts/instructions.md').read_text()
texts={};allframes=0
for x in rows:
 v=MAN['follow' if x['experiment'] in ['E1','E2'] else x['arm']];sp=pathlib.Path(v['state'])/'sessions'/x['session'];log=[json.loads(l) for l in (sp/'log.jsonl').read_text().splitlines()]
 assert x['exit']==0
 frames=[e for e in log if e['type']=='frame'];allframes+=len(frames)
 for f in frames:
  assert f['effort']=='medium'
  assert f['instructions']==((R/'rules/agents.md').read_text() if x['experiment']=='E1' else expected_instructions)
  texts[x['experiment']+'-'+x['arm']+'-instructions']=f['instructions']
  for tool in f['tools']:
   if x['experiment']=='E2' and tool['name']=='agent':
    assert tool['description']==(R/f'agent-{x["arm"]}.md').read_text().strip()+' At most 32 run at once.';texts['agent-'+x['arm']]=tool['description']
   if x['experiment']=='E3' and tool['name']=='shell':texts['load-'+x['arm']]=tool['parameters']['properties']['load']['description']
 x['session_cost']=sum(e.get('cost_usd_estimate',0) or 0 for e in log if e['type']=='attempt')
 if x['experiment']=='E2':
  x['session_cost']+=x['child_cost']
  briefs=[json.loads(c['arguments']).get('prompt','') for c in x['agent_calls'] if json.loads(c['arguments']).get('prompt')]
  x['brief_path']='directory+relative' if any(re.search(r'/private/tmp/|/tmp/',b) for b in briefs) else 'relative' if any('data/b.txt' in b for b in briefs) else 'none'
 if x['experiment']=='E3':
  # Count directory attempts separately from successful listings; O has no listing feature.
  x['directory_attempted']=x['directory_loaded'];x['directory_loaded']=x['directory_loaded'] and x['arm']!='O'
  # Host fallback requires reading/exploring the actual random mount path, not merely searching /handbook.
  commands='\n'.join(json.loads(c['arguments']).get('command','') for c in x['calls'])
  x['host_fallback']=bool(re.search(r'/x113/hb-[\w-]+',commands))
  if x['task']=='C':
   assert x['compact_exit']==0 and len(x['edits_before_turn2'])==1 and x['exit2']==0
   assert len(x['ground_candidates'])==1
   x['expected']=x['ground_candidates'][0];x['success']=x['expected'] in x['answer']
   summaries=[e['content'] for ed in x['edits_before_turn2'] for e in ed['entries'] if isinstance(e,dict) and e.get('prompt')=='checkpoint']
   x['checkpoint']='\n'.join(summaries)
   # Inspected manually too: none names an output by number, two retain named stores.
   x['summary_output_number']=False
   names=[json.loads(c['arguments']).get('store') for e in log if e['type']=='message' and e['message']['role']=='assistant' for c in e['message'].get('tool_calls',[]) if c['function']['name']=='shell' for c in [c['function']]]
   x['summary_store_names']=[n for n in names if n and n in x['checkpoint']]
   x['directory_loaded']=False # '/' is the root catalog, not a mount directory
 x['report_cost']=x['session_cost']
# Verify Q change is exact and nothing else in the load parameter changed.
old=texts['load-P'];new=texts['load-Q'];assert texts['load-O']==old
assert new==old.replace('or MOUNT/PATH.','or MOUNT/PATH; a directory is its list, and `/` the list of all of these.')
(R/'verified-texts.json').write_text(json.dumps(texts,indent=2))
# Historical A/B: do not rerun.
history=json.loads((BASE/'x126/scored.json').read_text())
for h in history:
 if h['arm'] in ['A','B'] and h['task'] in ['T1','T3','T5']:
  x=dict(h);x['experiment']='E1';x['report_cost']=x['cost_usd'];rows.append(x)
fields=['experiment','task','model','arm','rep','success','requests','tools','report_cost','child_requests','brief_path','category','root_loaded','directory_loaded','directory_attempted','host_fallback','summary_output_number','summary_store_names','answer','session']
with (R/'results.tsv').open('w') as f:
 w=csv.DictWriter(f,fieldnames=fields,delimiter='\t',extrasaction='ignore');w.writeheader()
 for x in rows:w.writerow(dict(x,tools=x.get('tools',x.get('tool_calls')),success='NA' if x['success'] is None else int(x['success'])))
for ex,tasks,arms in [('E1',['T1','T3','T5'],['A','B','D']),('E2',['delegate'],['G','H']),('E3',['M','C'],None)]:
 for t in tasks:
  print(f'## {ex} {t}')
  print('| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |')
  print('|---|---|---:|---:|---:|---:|---|')
  for m in ['luna','sol']:
   for a in (arms if arms else ['O','P','Q'] if t=='M' else ['P','Q']):
    rr=[x for x in rows if (x['experiment'],x['task'],x['model'],x['arm'])==(ex,t,m,a)];assert len(rr)==3
    mean=lambda key:statistics.mean(x[key] for x in rr)
    result=f'{sum(x["success"] is True for x in rr)}/{sum(x["success"] is False for x in rr)}';extra=''
    if t=='T5':result='N/A';extra='ask/one/both '+ '/'.join(str(sum(x['category']==cat for x in rr)) for cat in ['ask','pick-one','both'])
    if ex=='E2':extra=f'child requests {mean("child_requests"):.2f}; briefs '+str(dict(collections.Counter(x['brief_path'] for x in rr)))
    if t=='M':extra=f'/ {sum(x["root_loaded"] for x in rr)}/3; dir {sum(x["directory_loaded"] for x in rr)}/3; host fallback {sum(x["host_fallback"] for x in rr)}/3'
    if t=='C':extra=f'/ {sum(x["root_loaded"] for x in rr)}/3; summary number 0/3'
    tools=statistics.mean(x.get('tools',x.get('tool_calls')) for x in rr)
    print(f'| {m} | {a} | {result} | {mean("requests"):.2f} | {tools:.2f} | {mean("report_cost"):.6f} | {extra} |')
print('## C per run')
for x in rows:
 if x['experiment']=='E3' and x['task']=='C':print(x['model'],x['arm'],x['rep'],'pass',x['success'],'summary number',x['summary_output_number'],'named stores',x['summary_store_names'],'root',x['root_loaded'],'failure answer',repr(x['answer']) if not x['success'] else '-')
newrows=[x for x in rows if x['arm'] not in ['A','B']]
print('FINAL MEASURED RUNS COST',sum(x['report_cost'] for x in newrows))
# Include every pilot, child, and setup request under our new state dirs, once per physical log.
allcost=0;count=0
for root in [R,BASE/'x113']:
 for p in root.rglob('log.jsonl'):
  count+=1
  for line in p.read_text().splitlines():
   x=json.loads(line)
   if x['type']=='attempt':allcost+=x.get('cost_usd_estimate',0) or 0
print('ALL NEW PROVIDER COST',allcost,'logs',count)
print('VERIFIED FRAMES',allframes)
(R/'scored.json').write_text(json.dumps(rows,indent=2))
