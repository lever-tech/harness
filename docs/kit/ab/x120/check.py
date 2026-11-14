from pathlib import Path
import re,os,json,tempfile,subprocess,time,signal
R=Path('/tmp/lhs.FdBk/ab/x120');BIN='/tmp/lhs.FdBk/next/lh';s=Path('/Users/max/.config/lh/config.next.yaml').read_text()
def section(name):return re.search('^'+name+r':\s*\n(.*?)(?=^\S|\Z)',s,re.M|re.S)[1]
def entry(sec,name):return re.search(r'^  '+name+r':.*(?:\n(?!  \S|\S).*)*',sec,re.M)[0].rstrip()+'\n'
c='providers:\n'+''.join(entry(section('providers'),n) for n in ['chatgpt','anthropic'])+'models:\n'
for n in ['gpt','sol','luna','claude','haiku']:
 e=entry(section('models'),n)
 if n in ['sol','luna']:e=e.rstrip()[:-1]+', cache_ttl: 1h}\n'
 c+=e
c+='profiles:\n'+''.join(f'  {n}: {{model: models/{n}, effort: medium, policy: {{shell: allow, mcp: allow, agent: allow}}}}\n' for n in ['sol','luna','haiku'])
(R/'c.yaml').write_text(c);os.chmod(R/'c.yaml',0o600)
p=subprocess.run([BIN,'config','check','--config',str(R/'c.yaml')],capture_output=True,text=True);print(p.stdout,p.stderr);assert p.returncode==0
(R/'config-check.txt').write_text(p.stdout+p.stderr)
states={n:tempfile.mkdtemp(prefix=n[0]+'-',dir=R) for n in ['sol','luna','haiku']};(R/'states.json').write_text(json.dumps(states,indent=2))
results=[];total=0
for model in ['sol','luna','haiku']:
 sid='new';attempts=[]
 for turn,prompt in enumerate(['Run `seq 1 400` and answer only done.','Answer only ok.'],1):
  if total>.15:raise RuntimeError('Budget guard: child cost above $0.15; $0.05 in-flight margin, $0.10 reserved for controller')
  cmd=[BIN,'run','--config',str(R/'c.yaml'),'--state-dir',states[model],'--session',sid,'--json','--auto','--prompt',prompt]
  if turn==1:cmd+=['--profile',model]
  with (R/f'{model}-{turn}.ndjson').open('w') as out,(R/f'{model}-{turn}.err.txt').open('w') as err:
   process=subprocess.Popen(cmd,cwd=R,stdout=subprocess.PIPE,stderr=err,text=True,start_new_session=True)
   deadline=time.monotonic()+180
   # A watchdog bounds a blocked stdout read without delaying successful runs.
   import threading
   def stop(p=process):
    if p.poll() is None:os.killpg(p.pid,signal.SIGTERM)
   timer=threading.Timer(180,stop);timer.start()
   for line in process.stdout:
    observed_ms=time.time_ns()//1000000;out.write(line);out.flush();e=json.loads(line)
    if e['type']=='created':sid=e['session']
    if e.get('event',{}).get('type')=='record':
     data=e['event']['data'];record=data['record']
     if record['type']=='attempt':
      attempts.append(dict(turn=turn,seq=data['seq'],observed_ms=observed_ms,record=record));total+=record.get('cost_usd_estimate',0) or 0
   rc=process.wait();timer.cancel()
  print(model,turn,'exit',rc,'spend',total,flush=True)
  if rc!=0:raise RuntimeError('Run failed: '+str(R/f'{model}-{turn}.err.txt'))
 p=subprocess.run([BIN,'sessions','--config',str(R/'c.yaml'),'--state-dir',states[model],'--json'],capture_output=True,text=True,timeout=30)
 (R/f'{model}-sessions.ndjson').write_text(p.stdout);glances=[json.loads(l) for l in p.stdout.splitlines()]
 log=Path(states[model])/'sessions'/sid/'log.jsonl';records=[json.loads(l) for l in log.read_text().splitlines()]
 logged=[x for x in records if x['type']=='attempt'];assert [x['record'] for x in attempts]==logged
 result=dict(model=model,session=sid,attempts=attempts,glances=glances,log_header=records[0]);results.append(result)
 (R/'results.json').write_text(json.dumps(results,indent=2))
print('TOTAL',total)
for result in results:
 print(json.dumps(result,indent=2))
