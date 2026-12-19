"""Run with a built binary and a Go-generated offline fixture."""
import hashlib, json, os, pathlib, socket, sqlite3, subprocess, sys, tempfile, time, urllib.request, urllib.error
from pathlib import Path
binary, source, golden = map(Path,sys.argv[1:])
binary,source = binary.resolve(),source.resolve()
expected=json.loads(golden.read_bytes())
with tempfile.TemporaryDirectory() as folder:
 os.chdir(folder)
 with socket.socket() as s:
  s.bind(('127.0.0.1',0)); port=s.getsockname()[1]
 Path('config.yaml').write_text(f'''config-version: 8
server: {{host: 127.0.0.1, port: {port}}}
management: {{secret-key: test-only}}
''')
 digest=lambda:hashlib.sha256(source.read_bytes()).digest()
 before=digest()
 cmd=[binary,'--import-bbolt',source]
 subprocess.run(cmd,check=True)
 assert subprocess.run(cmd).returncode!=0 and before==digest()
 p=subprocess.Popen([binary])
 def get(path, key='test-only'):
  req=urllib.request.Request(f'http://127.0.0.1:{port}'+path,headers={'Authorization':'Bearer '+key})
  try:
   with urllib.request.urlopen(req,timeout=3) as r:return r.status,r.read()
  except urllib.error.HTTPError as e:return e.code,e.read()
 try:
  for _ in range(60):
   try:
    if get('/healthz')[0]==200:break
   except OSError:time.sleep(.05)
  assert get('/management.html')[0]==200
  root='/v8/management/observability/'
  paths=['usage/summary?from=2026-12-17&to=2026-12-19','usage/events','pricing/models']
  for path,want in zip(paths,expected):
   assert get(root+path,'wrong')[0]==401
   status,raw=get(root+path); got=json.loads(raw)
   assert status==200 and got==want,(path,got,want)
  assert get(root+'usage/events?limit=201')[0]==400
  assert get(root+'usage/summary?from=2024-01-01&to=2025-01-01')[0]==400
  assert json.loads(get(root+'usage/events?limit=1')[1])['next_before']==2
  assert len(json.loads(get(root+'usage/events?before=2')[1])['items'])==1
  def send(method,path,body=None):
   req=urllib.request.Request(f'http://127.0.0.1:{port}'+root+path,method=method,data=None if body is None else json.dumps(body).encode(),
    headers={'Authorization':'Bearer test-only','Content-Type':'application/json'})
   try:
    with urllib.request.urlopen(req,timeout=3) as r:return r.status,json.loads(r.read())
   except urllib.error.HTTPError as e:return e.code,json.loads(e.read())
  tiered={'revision':1,'provider':' OpenAI ','model':'Tiered','base_prices':{'input':1.5},'expression':'len > 5 ? tier("long", p*2) : p','source':'manual'}
  status,body=send('PUT','pricing/models',{**tiered,'revision':0})
  assert status==409 and body['error']['code']=='pricing_revision_conflict',body
  for bad in [{'base_prices':{'input':-1}},{'base_prices':{'input':'1'}},{'base_prices':{'input':0.1234567}},{'expression':'p - c'},{'provider':''}]:
   status,body=send('PUT','pricing/models',{**tiered,**bad})
   assert status==400 and body['error']['code']=='invalid_pricing',(bad,body)
  status,body=send('PUT','pricing/models',tiered)
  assert status==200 and body['revision']==2 and [m['model'] for m in body['models']]==['fixture','tiered'],body
  assert body['models'][1]=={'provider':'openai','model':'tiered','base_prices':{'input':1.5,'output':0,'cache_read':0,'cache_write':0},'expression':tiered['expression'],'source':'manual'},body
  assert json.loads(get(root+'pricing/models')[1])==body
  assert send('DELETE','pricing/models?revision=2&provider=openai&model=missing')[0]==404
  assert send('DELETE','pricing/models?revision=x&provider=openai&model=tiered')[1]['error']['code']=='invalid_revision'
  status,body=send('DELETE','pricing/models?revision=2&provider=OpenAI&model=tiered')
  assert status==200 and body['revision']==3 and len(body['models'])==1,body
  status,raw=get(root+'usage/summary?from=2026-12-17&to=2026-12-19&api_key=synthetic-testing-key-only')
  assert status==200 and json.loads(raw)['api_keys']==expected[0]['api_keys'],raw
  # Success resets the counter, so five failures must be consecutive (Go behavior).
  for key in ['','wrong','wrong','wrong','wrong']:assert get(root+'pricing/models',key)[0]==401
  status,raw=get(root+'pricing/models')
  assert status==403 and 'banned' in json.loads(raw)['error'],raw
  print('Go parity, source integrity, duplicate rejection, auth, filtering, bounds, pagination, pricing writes, ban and UI: OK')
 finally:p.terminate(); p.wait(timeout=5)
