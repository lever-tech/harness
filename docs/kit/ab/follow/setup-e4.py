from pathlib import Path
import tempfile,json,os,subprocess
r=Path('/tmp/lhs.FdBk/ab/follow');old=json.loads((r/'manifest.json').read_text());new={}
for a in ['Q','R']:
 d=r/('arm-'+a);d.mkdir(exist_ok=True)
 config=d/'c.yaml';config.write_text(Path(old['Q']['config']).read_text());os.chmod(config,0o600)
 new[a]={'binary':old['Q']['binary'] if a=='Q' else str(r/'R'),'config':str(config),'state':tempfile.mkdtemp(prefix='s',dir=d)}
 p=subprocess.run([new[a]['binary'],'config','check','--config',str(config)],capture_output=True,text=True);print(a,p.returncode,p.stdout,p.stderr)
(r/'e4-manifest.json').write_text(json.dumps(new,indent=2))
(r/'e4-out').mkdir();(r/'e4-runs').mkdir()
