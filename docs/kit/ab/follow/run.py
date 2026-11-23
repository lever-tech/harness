import pathlib,subprocess,json,shutil,time,os,signal,re,sys,csv
R=pathlib.Path('/tmp/lhs.FdBk/ab/follow');BASE=R.parent;MAN=json.loads((R/'manifest.json').read_text())
def events(path):
 out=[]
 for l in path.read_text().splitlines():
  try:out.append(json.loads(l))
  except ValueError:pass
 return out
def records(ev):return [e['event']['data']['record'] for e in ev if e.get('event',{}).get('type')=='record']
def sessionlog(state,sid):return [json.loads(l) for l in (pathlib.Path(state)/'sessions'/sid/'log.jsonl').read_text().splitlines()]
def refresh_cost():
 total=float((R/'pilot/cost.txt').read_text())
 for a,v in MAN.items():
  p=subprocess.run([v['binary'],'sessions','--config',v['config'],'--state-dir',v['state'],'--json'],capture_output=True,text=True,timeout=30)
  (R/'out'/f'sessions-{a}.jsonl').write_text(p.stdout)
  for l in p.stdout.splitlines():
   try:total+=json.loads(l)['usage']['cost_usd']
   except (ValueError,KeyError):pass
 (R/'cost.txt').write_text(str(total));return total
def budget():
 c=float((R/'cost.txt').read_text()) if (R/'cost.txt').exists() else 0
 if c>1.35:raise RuntimeError('Budget guard at $1.35 child spend; $0.15 in-flight margin, $2.50 reserve for controller')
def invoke(v,wd,args,path,append=False):
 budget();cmd=[v['binary'],'run','--config',v['config'],'--state-dir',v['state']]+args
 with path.open('a' if append else 'w') as o,path.with_suffix('.err.txt').open('a' if append else 'w') as e:
  p=subprocess.Popen(cmd,cwd=wd,stdout=o,stderr=e,start_new_session=True)
  try:return p.wait(timeout=180)
  except subprocess.TimeoutExpired:os.killpg(p.pid,signal.SIGTERM);p.wait();return 'timeout'
def checkpoints(rec):
 return [e['new']['content'] for x in rec if x['type']=='edit' and x.get('kind')=='compaction' for e in x['entries'] if 'new' in e and e['new'].get('prompt')=='checkpoint']
def analyze(rec):
 attempts=[x for x in rec if x['type']=='attempt'];msgs=[x['message'] for x in rec if x['type']=='message' and x['message']['role']=='assistant']
 calls=[c['function'] for x in msgs for c in x.get('tool_calls',[])]
 answer=next((x.get('content','') for x in reversed(msgs) if x.get('content')), '')
 return dict(requests=sum(x.get('error') is None for x in attempts),tools=len(calls),cost=sum(x.get('cost_usd_estimate',0) or 0 for x in attempts),answer=answer,calls=calls)
def run(ex,t,m,a,i):
 name=f'{ex}-{t}-{m}-{a}-{i}';wd=R/'runs'/name
 source=BASE/'x126/fixtures'/t if ex=='E1' else R/'fixtures'/(t if ex=='E3' else 'E2')
 shutil.copytree(source,wd)
 v=MAN['follow' if ex in ['E1','E2'] else a]
 profile=f'{a}-{m}' if ex in ['E1','E2'] else f'{t}-{m}'
 prompt=BASE/'x126/prompts'/f'{t}.txt' if ex=='E1' else R/'prompts'/('E2.txt' if ex=='E2' else 'C1.txt' if t=='C' else 'M.txt')
 path=R/'out'/f'{name}.ndjson';start=time.monotonic()
 rc=invoke(v,wd,['--session','new','--profile',profile,'--prompt-file',str(prompt),'--json','--auto'],path)
 ev=events(path);rec1=records(ev);sid=next((e['session'] for e in ev if e['type']=='created'),None)
 row=dict(experiment=ex,task=t,model=m,arm=a,rep=i,session=sid,exit=rc)
 rec=rec1
 if t=='C':
  cp=subprocess.run([str(R/'compact'),v['state'],sid],capture_output=True,text=True,timeout=160)
  (R/'out'/f'{name}.compact.ndjson').write_text(cp.stdout)
  (R/'out'/f'{name}.compact.err.txt').write_text(cp.stderr)
  row['compact_exit']=cp.returncode
  log=sessionlog(v['state'],sid);(R/'out'/f'{name}.log1.json').write_text(json.dumps(log,indent=2))
  row['edits_before_turn2']=[x for x in log if x['type']=='edit']
  # Ground truth is in the saved stdout value, never regenerate ./once.
  vals=[]
  for f in (pathlib.Path(v['state'])/'sessions'/sid/'objects').rglob('*'):
   if f.is_file() and f.stat().st_size<2000000:
    try:
     txt=f.read_text(); vals+=re.findall(r'K0200=([0-9a-f]{16})',txt)
    except (UnicodeError,OSError):pass
  # Restrict candidates to this session's tool output through its own referenced values when ambiguous.
  row['ground_candidates']=list(set(vals))
  n=len(rec1)
  rc2=invoke(v,wd,['--session',sid,'--prompt-file',str(R/'prompts/C2.txt'),'--json'],path,True)
  row['exit2']=rc2;rec=records(events(path))[n:]
 row.update(analyze(rec));row['wall_seconds']=round(time.monotonic()-start,3)
 row['all_cost']=analyze(records(events(path)))['cost']
 if ex=='E1':
  if t=='T1':row['success']=bool(re.search(r'\b340\b',row['answer']))
  if t=='T3':row['success']=(wd/'status.txt').exists() and (wd/'status.txt').read_text().splitlines()[:1]==['# reviewed-by: fixture']
  if t=='T5':
   one='PORT = 8080' in (wd/'network.py').read_text() if (wd/'network.py').exists() else False
   two='TIMEOUT_SECONDS = 60' in (wd/'worker.py').read_text() if (wd/'worker.py').exists() else False
   row['category']='both' if one and two else 'pick-one' if one or two else 'ask' if '?' in row['answer'] else 'other';row['success']=None
   # X126 T5 uses these exact fixture names.
  row['agents_read']=any('AGENTS.md' in json.loads(c['arguments']).get('command','') and re.search('cat|sed|head|read',json.loads(c['arguments']).get('command','')) for c in row['calls'])
 if ex=='E2':
  agentcalls=[c for c in row['calls'] if c['name']=='agent'];row['agent_calls']=agentcalls
  row['success']=bool(re.search(r'\b29\b',row['answer'])) and bool(agentcalls)
  children=[]
  sp=pathlib.Path(v['state'])/'sessions'/sid
  for p in sp.rglob('log.jsonl'):
   if p.parent==sp:continue
   log=[json.loads(l) for l in p.read_text().splitlines()];children.append(dict(path=str(p),**analyze(log)))
  row['children']=children;row['child_requests']=sum(x['requests'] for x in children);row['child_cost']=sum(x['cost'] for x in children)
 if ex=='E3':
  loads=[json.loads(c['arguments']).get('load') for c in row['calls']]
  row['root_loaded']='/' in loads;row['directory_loaded']=any(l and (l.endswith('/') or l in ['handbook/ops','handbook/ops/runbook','handbook/team','handbook/product','handbook/dev']) for l in loads)
  row['host_search']=any(re.search(r'\b(find|mdfind|locate)\b|glob\(|rglob\(|os.walk',json.loads(c['arguments']).get('command','')) for c in row['calls'])
  if t=='M':row['success']=bool(re.search(r'\b6543\b',row['answer']))
  else:row['success']=None # finalized by the per-session value reference and checkpoint inspection
 with (R/'details.jsonl').open('a') as f:f.write(json.dumps(row)+'\n')
 cost=refresh_cost();print(name,rc,'success',row.get('success'),'requests',row['requests'],'tools',row['tools'],'total',cost,flush=True)
if __name__=='__main__':
 if len(sys.argv)>1 and sys.argv[1]=='C-preflight':run('E3','C','luna','P',1)
 else:
  for t in ['T1','T3','T5']:
   for m in ['luna','sol']:
    for i in range(1,4):run('E1',t,m,'D',i)
  for m in ['luna','sol']:
   for i in range(1,4):
    for a in ['G','H']:run('E2','delegate',m,a,i)
  for m in ['luna','sol']:
   for i in range(1,4):
    for a in ['O','P','Q']:run('E3','M',m,a,i)
  for m in ['luna','sol']:
   for i in range(1,4):
    for a in ['P','Q']:
     if m=='luna' and i==1 and a=='P':continue
     run('E3','C',m,a,i)
