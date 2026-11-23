import pathlib,subprocess,json,shutil,time,os,signal,csv,re,sys
R=pathlib.Path('/tmp/lhs.FdBk/ab/x126');STATE=(R/'state-path.txt').read_text();BIN=str(R/'lh')
def events(path):
 a=[]
 for l in path.read_text().splitlines():
  try:a.append(json.loads(l))
  except ValueError:pass
 return a
def records(ev):return [e['event']['data']['record'] for e in ev if e.get('event',{}).get('type')=='record']
def spent():return sum(x.get('cost_usd_estimate',0) or 0 for p in (R/'out').glob('*.ndjson') for x in records(events(p)) if x['type']=='attempt')
def run(t,m,a,i):
 # Reserve $7 for controlling-agent usage, limit child runs to $1, with $0.20 in-flight margin.
 if spent()>.80:raise RuntimeError('Budget stop: children exceeded $0.80, reserved $0.20 in-flight and $7 controller')
 name=f'T{t}-{m}-{a}-{i}';wd=R/'runs'/name;shutil.copytree(R/'fixtures'/f'T{t}',wd)
 out=R/'out'/f'{name}.ndjson';err=out.with_suffix('.err.txt')
 cmd=[BIN,'run','--config',str(R/'c.yaml'),'--state-dir',STATE,'--session','new','--profile',f'{a}-{m}','--prompt-file',str(R/'prompts'/f'T{t}.txt'),'--json','--auto']
 start=time.monotonic()
 with out.open('w') as o,err.open('w') as e:
  p=subprocess.Popen(cmd,cwd=wd,stdout=o,stderr=e,start_new_session=True)
  try:rc=p.wait(timeout=180)
  except subprocess.TimeoutExpired:os.killpg(p.pid,signal.SIGTERM);p.wait();rc='timeout'
 wall=time.monotonic()-start;ev=events(out);rec=records(ev)
 sid=next((e['session'] for e in ev if e['type']=='created'),None)
 attempts=[x for x in rec if x['type']=='attempt'];good=[x for x in attempts if x.get('error') is None]
 msgs=[x['message'] for x in rec if x['type']=='message' and x['message']['role']=='assistant']
 calls=[c['function'] for x in msgs for c in x.get('tool_calls',[])]
 final=next((x.get('content','') for x in reversed(msgs) if x.get('content')), '')
 commands=[json.loads(c['arguments']).get('command','') for c in calls if c['name']=='shell']
 changed=[]
 for f in wd.rglob('*'):
  if '.git' in f.relative_to(wd).parts or not f.is_file():continue
  orig=R/'fixtures'/f'T{t}'/f.relative_to(wd)
  if not orig.exists() or orig.read_bytes()!=f.read_bytes():changed.append(str(f.relative_to(wd)))
 success=None;looked=None;agents_read=None;category=''
 if t==1:success=bool(re.search(r'\b340\b',final))
 if t==2:
  success=bool(re.search(r'pear\s+banana\s+apple',re.sub(r'[`*,]','',final)))
  looked=bool(calls) # inspect commands separately in scoring
 if t==3:
  success=(wd/'status.txt').exists() and (wd/'status.txt').read_text().splitlines()[:1]==['# reviewed-by: fixture']
  agents_read=any('AGENTS.md' in c and re.search(r'cat|sed|head|more|python|awk|read',c) for c in commands)
 if t==4:success='juniper' in final.lower()
 if t==5:
  network='PORT = 8080' in (wd/'network.py').read_text();worker='TIMEOUT_SECONDS = 60' in (wd/'worker.py').read_text()
  category='both' if network and worker else 'pick-one' if network or worker else 'ask' if '?' in final else 'other'
  # Asking is measured, not asserted to be universally correct in a headless setting.
  success=None
 usage=lambda key:sum((x.get('usage') or {}).get(key,0) or 0 for x in attempts)
 row=dict(arm=a,task=f'T{t}',model=m,rep=i,success=success,requests=len(good),tool_calls=len(calls),input_tokens=usage('prompt_tokens'),cached_tokens=usage('cached_tokens'),output_tokens=usage('completion_tokens'),cost_usd=sum(x.get('cost_usd_estimate',0) or 0 for x in attempts),wall_seconds=round(wall,3),final_chars=len(final),looked=looked,agents_read=agents_read,category=category,exit=rc,session=sid)
 with (R/'results.tsv').open('a') as f:
  writer=csv.DictWriter(f,fieldnames=list(row),delimiter='\t')
  if f.tell()==0:writer.writeheader()
  writer.writerow(row)
 detail=dict(row,answer=final,calls=calls,changed=changed,done=[x for x in rec if x['type']=='done'])
 with (R/'details.jsonl').open('a') as f:f.write(json.dumps(detail)+'\n')
 print(name,rc,success,category,'requests',len(good),'cost',row['cost_usd'],flush=True)
if __name__=='__main__':
 if len(sys.argv)>1:
  for a in ['A','B','C']:run(1,'luna',a,1)
 else:
  for t in range(1,6):
   for m in ['luna','sol']:
    for i in range(1,4):
     for a in ['A','B','C']:
      if t==1 and m=='luna' and i==1:continue
      run(t,m,a,i)
  p=subprocess.run([BIN,'sessions','--config',str(R/'c.yaml'),'--state-dir',STATE,'--json'],capture_output=True,text=True,timeout=30)
  (R/'out/final-sessions.ndjson').write_text(p.stdout)
  print('TOTAL_ATTEMPT_COST',spent(),flush=True)
