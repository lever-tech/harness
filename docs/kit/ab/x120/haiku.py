from pathlib import Path
import subprocess,json,time,threading,os,signal
R=Path('/tmp/lhs.FdBk/ab/x120');BIN='/tmp/lhs.FdBk/next/lh';states=json.loads((R/'states.json').read_text());results=json.loads((R/'results.json').read_text());total=sum(a['record'].get('cost_usd_estimate',0) or 0 for x in results for a in x['attempts'])
for model in ['haiku']:
 sid='new';attempts=[]
 for turn,prompt in enumerate(['Run `seq 1 400` and answer only done.','Answer only ok.'],1):
  if model=='sol' and turn==1:
   ev=[json.loads(l) for l in (R/'sol-1.ndjson').read_text().splitlines()];sid=ev[0]['session']
   rec=[e['event']['data'] for e in ev if e.get('event',{}).get('type')=='record']
   for pos,x in enumerate(rec):
    a=x['record']
    if a['type']!='attempt':continue
    # Initial capture was interrupted before observations were persisted. Retain independent host-side proxies.
    later=[q['record']['message']['result']['started_ms'] for q in rec[pos+1:] if q['record']['type']=='message' and q['record']['message']['role']=='tool' and q['record']['message'].get('result',{}).get('started_ms')]
    observed=later[0] if later else (R/'sol-1.ndjson').stat().st_mtime_ns//1000000
    attempts.append(dict(turn=1,seq=x['seq'],observed_ms=observed,observation='subsequent tool started_ms' if later else 'captured NDJSON file mtime',record=a));total+=a.get('cost_usd_estimate',0) or 0
   continue
  if total>.15:raise RuntimeError('Budget guard at $0.15 children, $0.05 in-flight reserve and $0.10 controller reserve')
  cmd=[BIN,'run','--config',str(R/'c.yaml'),'--state-dir',states[model],'--session',sid,'--json','--prompt',prompt]
  if turn==1:cmd+=['--profile',model,'--auto']
  with (R/f'{model}-{turn}.ndjson').open('w') as out,(R/f'{model}-{turn}.err.txt').open('w') as err:
   p=subprocess.Popen(cmd,cwd=R,stdout=subprocess.PIPE,stderr=err,text=True,start_new_session=True)
   def stop(p=p):
    if p.poll() is None:os.killpg(p.pid,signal.SIGTERM)
   timer=threading.Timer(180,stop);timer.start()
   for line in p.stdout:
    observed=time.time_ns()//1000000;out.write(line);out.flush();e=json.loads(line)
    if e['type']=='created':sid=e['session']
    if e.get('event',{}).get('type')=='record' and e['event']['data']['record']['type']=='attempt':
     data=e['event']['data'];a=data['record'];attempts.append(dict(turn=turn,seq=data['seq'],observed_ms=observed,observation='live reader wall clock',record=a));total+=a.get('cost_usd_estimate',0) or 0
     with (R/'observations.jsonl').open('a') as f:f.write(json.dumps(dict(model=model,**attempts[-1]))+'\n')
   rc=p.wait();timer.cancel()
  print(model,turn,'exit',rc,'spend',total,flush=True)
  if rc!=0:raise RuntimeError('Run failure; inspect '+str(R/f'{model}-{turn}.err.txt'))
 p=subprocess.run([BIN,'sessions','--config',str(R/'c.yaml'),'--state-dir',states[model],'--json'],capture_output=True,text=True,timeout=30)
 (R/f'{model}-sessions.ndjson').write_text(p.stdout);glances=[json.loads(l) for l in p.stdout.splitlines()]
 records=[json.loads(l) for l in (Path(states[model])/'sessions'/sid/'log.jsonl').read_text().splitlines()]
 logged=[x for x in records if x['type']=='attempt']
 assert len(logged)==len(attempts)
 for a,b in zip(attempts,logged):
  assert a['record']['usage']==b['usage'] and a['record']['ended_unix_ms']==b['ended_unix_ms']
  a['record']=b
 results.append(dict(model=model,session=sid,attempts=attempts,glances=glances,log_header=records[0]));(R/'results.json').write_text(json.dumps(results,indent=2))
print('TOTAL',total)
for x in results:print(json.dumps(x,indent=2))
