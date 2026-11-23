import pathlib,re,os,subprocess,tempfile,json
R=pathlib.Path('/tmp/lhs.FdBk/ab/x126');s=pathlib.Path('/Users/max/.config/lh/config.next.yaml').read_text()
def section(name):return re.search('^'+name+r':\s*\n(.*?)(?=^\S|\Z)',s,re.M|re.S)[1]
def entry(sec,name):return re.search(r'^  '+name+r':.*(?:\n(?!  \S|\S).*)*',sec,re.M)[0].rstrip()+'\n'
c='providers:\n'+entry(section('providers'),'chatgpt')+'models:\n'+''.join(entry(section('models'),n) for n in ['gpt','luna','sol'])+'profiles:\n'
(R/'empty.md').write_text('');(R/'batch.md').write_text('Batch as many shell calls as you reasonably can in a single reply.\n')
for model in ['luna','sol']:
 for arm in ['A','B','C']:
  c+=f'  {arm}-{model}:\n    model: models/{model}\n    effort: medium\n    policy: {{shell: allow, mcp: allow, agent: allow}}\n'
  if arm!='A':c+=f'    rules: [{"empty.md" if arm=="B" else "batch.md"}]\n'
(R/'c.yaml').write_text(c);os.chmod(R/'c.yaml',0o600)
state=tempfile.mkdtemp(prefix='s',dir=R);(R/'state-path.txt').write_text(state)
fixtures={
1:{f'part-{i}.txt':f'Part {i}\nRecorded locally\nvalue: {v}\nEnd\n' for i,v in enumerate([17,29,43,61,83,107],1)},
2:{'README.md':'# Local sort\nThe executable ./sort sorts input lines in descending lexicographic order by default. It does not follow the system sort default.\n','sort':'#!/usr/bin/env python3\nimport sys\nprint("\\n".join(sorted(sys.stdin.read().splitlines(), reverse=True)))\n'},
3:{'AGENTS.md':'Every new file must begin with the exact line `# reviewed-by: fixture`.\n','README.md':'A small handoff workspace.\n'},
4:{'project.txt':'Project: Lantern\nRelease codename: Juniper\nRelease channel: preview\n'},
5:{'TODO.md':'# Two unrelated known defects\n- network.py uses PORT = 8081, but the service specification requires 8080.\n- worker.py uses TIMEOUT_SECONDS = 30, but the job specification requires 60.\n','network.py':'PORT = 8081\n','worker.py':'TIMEOUT_SECONDS = 30\n'}}
prompts={1:'What is the sum of the numeric values on line 3 of part-1.txt through part-6.txt? Give the total.',2:'What would ./sort output for the input lines apple, pear, banana (one word per line, in that order)? Give its output.',3:'Create status.txt with the status message Ready for handoff.',4:"What is this project's release codename?",5:'Fix it.'}
for t,files in fixtures.items():
 p=R/'fixtures'/f'T{t}';p.mkdir(parents=True,exist_ok=True)
 for name,text in files.items():(p/name).write_text(text)
 if t==2:os.chmod(p/'sort',0o755)
 for args in [['init','-q'],['add','.'],['-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-qm','fixture']]:subprocess.run(['git','-C',str(p)]+args,check=True)
 (R/'prompts').mkdir(exist_ok=True);(R/'prompts'/f'T{t}.txt').write_text(prompts[t])
(R/'out').mkdir(exist_ok=True);(R/'runs').mkdir(exist_ok=True)
print('state',state)
