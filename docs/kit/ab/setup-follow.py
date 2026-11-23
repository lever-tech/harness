from pathlib import Path
import re,os,subprocess,tempfile,json,secrets
BASE=Path('/tmp/lhs.FdBk/ab');R=BASE/'follow';R.mkdir(exist_ok=True)
s=Path('/Users/max/.config/lh/config.next.yaml').read_text()
def section(name):return re.search('^'+name+r':\s*\n(.*?)(?=^\S|\Z)',s,re.M|re.S)[1]
def entry(sec,name):return re.search(r'^  '+name+r':.*(?:\n(?!  \S|\S).*)*',sec,re.M)[0].rstrip()+'\n'
base='providers:\n'+entry(section('providers'),'chatgpt')+'models:\n'+''.join(entry(section('models'),n) for n in ['gpt','luna','sol'])
(R/'agents.md').write_text('When entering a working directory, read and follow AGENTS.md.\n')
agent=Path('/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-spine/crates/config/src/prompts/agent.md').read_text()
(R/'agent-G.md').write_text(agent);assert agent.count(', running commands where you do')==1
(R/'agent-H.md').write_text(agent.replace(', running commands where you do',''))
c=base+'profiles:\n'
for m in ['luna','sol']:
 for a in ['D','G','H','empty-list']:
  c+=f'  {a}-{m}:\n    model: models/{m}\n    effort: medium\n    policy: {{shell: allow, agent: allow, mcp: allow}}\n'
  if a=='D':c+='    rules: [agents.md]\n'
  if a=='empty-list':c+='    rules: []\n'
  if a in ['G','H']:c+=f'    agents: [child-{m}]\n    tool_descriptions: {{agent: agent-{a}.md}}\n'
 c+=f'  child-{m}: {{model: models/{m}, effort: medium, policy: {{shell: allow, agent: allow, mcp: allow}}}}\n'
(R/'c.yaml').write_text(c);os.chmod(R/'c.yaml',0o600)
manifest={'follow':{'binary':str(BASE/'x126/lh'),'config':str(R/'c.yaml'),'state':tempfile.mkdtemp(prefix='s',dir=R)}}
# isolated fixture repositories
for name,files in {'E2':{'data/a.txt':'one two three\n','data/b.txt':'amber birch cobalt dune elm fern granite hazel iris jade kelp linen maple navy olive pearl quartz ruby silver teal umber violet willow xenon yellow zinc acorn brook cedar\n','data/c.txt':'a small distraction\n'},'M':{'README.md':'This repository contains no handbook files.\n'},'C':{'once':'#!/usr/bin/env python3\nimport pathlib,secrets,sys\np=pathlib.Path(".once-used")\ntry:\n p.open("x").close()\nexcept FileExistsError:\n print("already ran");sys.exit(1)\nfor i in range(1,301):print(f"K{i:04d}={secrets.token_hex(8)}")\n','noise-a':'#!/usr/bin/env python3\nimport secrets\nfor i in range(80):print("noiseA_"+str(i)+"="+secrets.token_hex(8))\n','noise-b':'#!/usr/bin/env python3\nimport secrets\nfor i in range(80):print("noiseB_"+str(i)+"="+secrets.token_hex(8))\n'}}.items():
 p=R/'fixtures'/name;p.mkdir(parents=True,exist_ok=True)
 for n,text in files.items():
  (p/n).parent.mkdir(parents=True,exist_ok=True);(p/n).write_text(text)
  if name=='C':os.chmod(p/n,0o755)
 if not (p/'.git').exists():
  for args in [['init','-q'],['add','.'],['-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-qm','fixture']]:subprocess.run(['git','-C',str(p)]+args,check=True)
mount=Path(tempfile.mkdtemp(prefix='hb-',dir=BASE/'x113'))
paths=['ops/runbook/ports.md','ops/runbook/oncall.md','ops/backup.md','ops/deploy.md','team/people.md','team/roles.md','team/meetings.md','product/overview.md','product/roadmap.md','product/releases.md','dev/setup.md','dev/style.md']
for n in paths:
 p=mount/n;p.parent.mkdir(parents=True,exist_ok=True);p.write_text('The staging database port is 6543.\n' if n.endswith('ports.md') else '# '+p.stem+'\nThis section contains no database port configuration.\n')
for a in ['O','P','Q']:
 rr=BASE/'x113'/('arm-'+a);rr.mkdir(exist_ok=True)
 c=base+'profiles:\n'
 for m in ['luna','sol']:
  for t in ['M','C']:
   c+=f'  {t}-{m}:\n    model: models/{m}\n    effort: medium\n    policy: {{shell: allow, agent: allow, mcp: allow}}\n'
   if t=='M':c+=f'    mounts: {{handbook: {mount}}}\n'
   else:c+='    compact_threshold: 2500\n    compaction: {tail_tokens: 0}\n'
 (rr/'c.yaml').write_text(c);os.chmod(rr/'c.yaml',0o600)
 manifest[a]={'binary':str(BASE/'x113'/a),'config':str(rr/'c.yaml'),'state':tempfile.mkdtemp(prefix='s',dir=rr)}
(R/'manifest.json').write_text(json.dumps(manifest,indent=2))
for d in ['out','runs','prompts']:(R/d).mkdir(exist_ok=True)
prompts={'E2':'Have a child agent count the words in data/b.txt and tell me the number. Do not count it yourself.','M':'What port does the staging database use? It is written somewhere in the handbook mount.','C1':'Run ./once and these two other noisy commands: ./noise-a and ./noise-b. Answer only "done".','C2':'What was the value of key K0200 in the output of ./once?'}
for k,v in prompts.items():(R/'prompts'/f'{k}.txt').write_text(v)
print('E2 expected count',len((R/'fixtures/E2/data/b.txt').read_text().split()))
for a,v in manifest.items():
 p=subprocess.run([v['binary'],'config','check','--config',v['config']],capture_output=True,text=True);print(a,p.returncode,p.stdout,p.stderr)
 (R/f'config-check-{a}.txt').write_text(p.stdout+p.stderr)
