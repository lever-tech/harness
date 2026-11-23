from pathlib import Path
from http.server import HTTPServer,BaseHTTPRequestHandler
import tempfile,threading,json,subprocess
r=Path('/tmp/lhs.FdBk/ab/follow');requests=[]
class Handler(BaseHTTPRequestHandler):
 def log_message(self,*args):pass
 def do_POST(self):
  body=json.loads(self.rfile.read(int(self.headers['Content-Length'])));requests.append(body)
  n=len(requests);text='mock summary' if n==2 else 'done'
  item={'type':'message','id':f'message-{n}','role':'assistant','status':'completed','content':[{'type':'output_text','text':text}]}
  events=[{'type':'response.created','response':{'id':f'response-{n}'}},{'type':'response.output_item.added','output_index':0,'item':item},{'type':'response.output_item.done','output_index':0,'item':item},{'type':'response.completed','response':{'id':f'response-{n}','output':[item]}}]
  data=''.join('data: '+json.dumps(e)+'\n\n' for e in events).encode()
  self.send_response(200);self.send_header('Content-Type','text/event-stream');self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data)
server=HTTPServer(('127.0.0.1',0),Handler);threading.Thread(target=server.serve_forever,daemon=True).start()
state=tempfile.mkdtemp(prefix='verify-',dir=r/'arm-R');(r/'e4-verify-state.txt').write_text(state)
c=r/'arm-R/verify.yaml';c.write_text(f'providers:\n  local: {{endpoint: http://127.0.0.1:{server.server_port}/responses, wire: openai_responses}}\nmodels:\n  local: {{provider: providers/local, id: local}}\nprofiles:\n  local: {{model: models/local, compaction: {{tail_tokens: 0}}}}\n')
base=[str(r/'R'),'run','--config',str(c),'--state-dir',state,'--json']
p=subprocess.run(base+['--session','new','--profile','local','--auto','--prompt','Reply done.'],capture_output=True,text=True,timeout=30);assert p.returncode==0,p.stderr
sid=json.loads(p.stdout.splitlines()[0])['session']
p2=subprocess.run([str(r/'compact'),state,sid],capture_output=True,text=True,timeout=30);assert p2.returncode==0,p2.stderr
p3=subprocess.run(base+['--session',sid,'--prompt','What was the old output?'],capture_output=True,text=True,timeout=30);assert p3.returncode==0,p3.stderr
(r/'e4-out/verified-wire-requests.json').write_text(json.dumps(requests,indent=2))
expected="Checkpoint from earlier work. Continue the user's task using this summary and the verbatim messages that follow; do not summarize again. Outputs of earlier calls remain stored: `load` of `/` lists them."
third=json.dumps(requests[2]);assert expected in third
print('Captured actual R wire body at local verification endpoint; checkpoint prefix exactly:');print(expected)
server.shutdown()
