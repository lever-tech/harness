from pathlib import Path
source=Path('/tmp/lhs.FdBk/ab/follow/run.py').read_text().split("if __name__=='__main__':")[0]
source=source.replace("ex=='E3'","ex in ['E3','E4']")
source=source.replace("R/'manifest.json'","R/'e4-manifest.json'").replace("R/'out'","R/'e4-out'").replace("R/'runs'","R/'e4-runs'").replace("R/'details.jsonl'","R/'e4-details.jsonl'")
exec(compile(source,'run-e4-kit','exec'))
def refresh_cost():
 total=float((R/'e4-invalid-fixture/e4-cost.txt').read_text())
 for a,v in MAN.items():
  for p in (pathlib.Path(v['state'])/'sessions').rglob('log.jsonl'):
   for line in p.read_text().splitlines():
    x=json.loads(line)
    if x['type']=='attempt':total+=x.get('cost_usd_estimate',0) or 0
 (R/'e4-cost.txt').write_text(str(total));return total
def budget():
 cost=float((R/'e4-cost.txt').read_text()) if (R/'e4-cost.txt').exists() else 0
 if cost>.65:raise RuntimeError('E4 child budget stop: $0.65 reached; $0.10 in-flight margin, $0.75 reserved for controller')
for rep in range(1,6):
 for model in ['luna','sol']:
  run('E4','C',model,'R',rep)
  if rep<=2:run('E4','C',model,'Q',rep+3)
