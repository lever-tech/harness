import os,sys,json,time,subprocess,tempfile,selectors,signal,fcntl,random,hashlib,shlex
from pathlib import Path
ROOT=Path('/tmp/lhn-i7/long');ROOT.mkdir(exist_ok=True)
BIN='/tmp/lhs.FdBk/x100/lh.note';CONFIG='/Users/max/.config/lh/config.next.yaml'
RATES={'luna':.125,'sol':2.5,'opus':8,'haiku':.2,'astra':10,'selfhost-ai':20,'fable':16}
def locked_update(fn):
 with (ROOT/'budget.lock').open('a+') as lock:
  fcntl.flock(lock,fcntl.LOCK_EX)
  p=ROOT/'budget.json';x=json.loads(p.read_text()) if p.exists() else {'spent':0.,'reserved':{}}
  result=fn(x);p.write_text(json.dumps(x));return result

def daemon_pids(state):
 out=subprocess.check_output(['ps','-axo','pid=,command='],text=True);found=[]
 for row in out.splitlines():
  b=row.strip().split(None,1)
  if len(b)!=2:continue
  try:a=shlex.split(b[1])
  except ValueError:continue
  if len(a)>1 and a[0]==BIN and a[1]=='daemon' and '--state-dir' in a and os.path.realpath(a[a.index('--state-dir')+1])==os.path.realpath(state):found.append(int(b[0]))
 return found

def call(state,profile,session,prompt,cwd,label,file=False):
 reserve=.02 if label.startswith('preflight') else (0.45 if profile=='fable' else max(.05,RATES[profile]*.065))
 def claim(x):
  if x['spent']+sum(x['reserved'].values())+reserve>7.5:return False
  x['reserved'][label]=reserve;return True
 if not locked_update(claim):return {'error':'cost-cap reservation refused','label':label}
 args=[BIN,'run','--config',CONFIG,'--state-dir',state,'--session',session,'--json','--prompt-file' if file else '--prompt',prompt]
 if session=='new':args+=['--profile',profile]
 before=daemon_pids(state);start=time.time();p=subprocess.Popen(args,cwd=cwd,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
 sel=selectors.DefaultSelector();sel.register(p.stdout,selectors.EVENT_READ,'out');sel.register(p.stderr,selectors.EVENT_READ,'err')
 raw=bytearray();err=bytearray();buf=b'';attempts=[];created=None;answer=None;stop=None
 def walk(x):
  if isinstance(x,dict):
   if x.get('type') in ['created','attempt','message']:
    yield x;return
   for v in x.values():yield from walk(v)
  elif isinstance(x,list):
   for v in x:yield from walk(v)
 try:
  while sel.get_map():
   for key,_ in sel.select(.25):
    b=os.read(key.fileobj.fileno(),65536)
    if not b:sel.unregister(key.fileobj);continue
    if key.data=='err':err.extend(b);continue
    raw.extend(b);buf+=b
    while b'\n' in buf:
     line,buf=buf.split(b'\n',1)
     try:records=list(walk(json.loads(line)))
     except ValueError:continue
     for r in records:
      if r.get('type')=='created':created=r['session']
      if r.get('type')=='attempt':attempts.append(dict(r,observed_at=time.time()))
      if r.get('type')=='message':
       m=r.get('message',r)
       if m.get('role')=='assistant' and m.get('content') and not m.get('tool_calls'):answer=m['content']
   cost=sum(a.get('cost_usd_estimate') or 0 for a in attempts)
   if stop is None and (time.time()-start>180 or len(raw)>16*1024*1024 or cost>reserve or len(attempts)>4):stop='request safety bound';p.terminate()
   if stop and time.time()-start>195:p.kill()
  code=p.wait()
 finally:
  if p.poll() is None:p.kill()
  (ROOT/(label+'.ndjson')).write_bytes(raw)
 cost=sum(a.get('cost_usd_estimate') or 0 for a in attempts)
 def finish(x):
  x['reserved'].pop(label,None);x['spent']+=cost
 locked_update(finish)
 result=dict(daemon_before=before,daemon_after=daemon_pids(state),label=label,profile=profile,session=created or session,start=start,end=time.time(),exit=code,attempts=attempts,cost=cost,answer=answer,stderr=err.decode(errors='replace'),stop=stop)
 (ROOT/(label+'.json')).write_text(json.dumps(result,indent=2));return result

def series(profile,arm):
 state=(ROOT/'state').read_text().strip();cwd=os.path.realpath(tempfile.mkdtemp(prefix=f'lhn-i7-{profile}-{arm}-'))
 # Common English words predominantly tokenize as one token after a space.
 words='the of and to in a is that for it as was with be by on not he this are or his from at which but have an had they you were their one all we can her has there been if more when will would who so no out do what up about into than them could only other new some time these two may then first any like now my such make over our even most me state after also made many did must before back see through way where get much go well your know should down work year because come people just say each those take day good how long world very still own use last great here'.split()
 n=14500 if profile=='fable' else 39000
 seed=int.from_bytes(os.urandom(8),'big');rng=random.Random(seed)
 prefix=' '.join(rng.choice(words) for _ in range(n))+'\nReply with the single word ok.\n'
 pf=ROOT/f'{profile}-{arm}-prefix.txt';pf.write_text(prefix)
 meta={'profile':profile,'series':arm,'cwd':cwd,'seed':seed,'words':n,'prefix_sha256':hashlib.sha256(prefix.encode()).hexdigest()};(ROOT/f'{profile}-{arm}-meta.json').write_text(json.dumps(meta))
 initial=call(state,profile,'new',str(pf),cwd,f'{profile}-{arm}-initial',True)
 print(json.dumps(initial),flush=True)
 if initial.get('exit')!=0 or initial.get('session')=='new':return
 session=initial['session'];gaps={'C':[90,180],'D':[120,240],'E':[360]}[arm];previous=initial['end']
 for idx,gap in enumerate(gaps):
  due=previous+60*gap
  status={'session':session,'next_probe':idx,'gap_minutes':gap,'due':due,'previous_end':previous};(ROOT/f'{profile}-{arm}-status.json').write_text(json.dumps(status))
  time.sleep(max(0,due-time.time()))
  r=call(state,profile,session,'Say ok.',cwd,f'{profile}-{arm}-probe{idx}')
  r['gap_minutes']=gap;r['actual_idle_seconds']=r.get('start',time.time())-previous
  (ROOT/f'{profile}-{arm}-probe{idx}.json').write_text(json.dumps(r,indent=2));print(json.dumps(r),flush=True)
  if 'error' in r:return
  previous=r['end']
 (ROOT/f'{profile}-{arm}-status.json').write_text(json.dumps({'done':True,'session':session,'end':time.time()}))

if __name__=='__main__':
 if sys.argv[1]=='series':series(sys.argv[2],sys.argv[3])
 elif sys.argv[1]=='preflight':
  state=(ROOT/'state').read_text().strip()
  for profile in sys.argv[2:]:
   cwd=tempfile.mkdtemp(prefix='lhn-i7-check-')
   r=call(state,profile,'new','Reply with the single word ok.',cwd,'preflight-'+profile)
   print(json.dumps(r),flush=True)
